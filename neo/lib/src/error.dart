import 'package:neo/src/diagnostic_format.dart';
import 'package:neo/src/import_resolution.dart' show ScopeIssue;
import 'package:neo_parser/neo_parser.dart';

sealed class NeoError {
  const NeoError._(this.title, this.message, this.rootNode, this.severity);

  final String title;
  final String message;
  final SyntaxNode rootNode;
  final int severity;

  /// Whether this diagnostic should fail a build (LSP severity 1).
  bool get isError => severity == 1;

  String printable() =>
      formatDiagnostic(title, message, rootNode.span, severity);

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is NeoError &&
          runtimeType == other.runtimeType &&
          message == other.message;

  @override
  int get hashCode => Object.hash(runtimeType, message);
}

class UnexpectedReturn extends NeoError {
  const UnexpectedReturn(SyntaxNode rootNode)
      : super._(
            'Unexpected return',
            'Expression returned a value, but it was not assigned to anything',
            rootNode,
            1);
}

class MissingReturn extends NeoError {
  const MissingReturn(SyntaxNode rootNode)
      : super._('Missing return',
            'Expression must return a value, but none was found', rootNode, 1);
}

class TopLevelExpression extends NeoError {
  const TopLevelExpression(SyntaxNode rootNode)
      : super._(
            'Top level expression',
            'Top level expressions are not allowed, they must be in an assign, comb, or sequential block',
            rootNode,
            1);
}

class NestedLogicBlock extends NeoError {
  const NestedLogicBlock(SyntaxNode rootNode)
      : super._(
            'Nested logic block',
            'Logic blocks cannot be nested, they must be at the top level of a module',
            rootNode,
            1);
}

class InvalidConditionalExpression extends NeoError {
  const InvalidConditionalExpression(SyntaxNode rootNode)
      : super._(
            'Invalid conditional expression',
            'Only assignment expressions and if statements supported in a logic block',
            rootNode,
            1);
}

class IllegalComplexExpression extends NeoError {
  const IllegalComplexExpression(SyntaxNode rootNode)
      : super._('Illegal complex expression',
            'Complex expressions are not allowed in this context', rootNode, 1);
}

class UnsupportedOperator extends NeoError {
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

class SelectNotSupported extends NeoError {
  const SelectNotSupported(SyntaxNode rootNode, String type)
      : super._(
            'Select used on unsupported type',
            'Select is not supported for type $type, only for int and bits',
            rootNode,
            1);
}

class UnassignedWireInBranch extends NeoError {
  const UnassignedWireInBranch(SyntaxNode rootNode)
      : super._(
            'Wire unnasigned in branch',
            'A wire is left unnasigned under a branch within an assign statement.',
            rootNode,
            1);
}

class UnknownType extends NeoError {
  UnknownType(IdentifierExpression typeExpression)
      : super._(
            'Unknown type',
            'Could not find the type "${typeExpression.value}".',
            typeExpression,
            1);
}

class UnknownIdentifier extends NeoError {
  UnknownIdentifier(IdentifierExpression rootNode)
      : super._('Unknown identifier',
            'Could not find the identifier "${rootNode.value}".', rootNode, 1);
}

class InputWithValue extends NeoError {
  InputWithValue(SyntaxNode rootNode)
      : super._('Input with value',
            'Inputs cannot have a value assigned to them.', rootNode, 1);
}

class IncompatibleAssignment extends NeoError {
  IncompatibleAssignment(
      SyntaxNode rootNode, String valueType, String targetType)
      : super._(
            'Incompatible assignment',
            'The assigned value of type "$valueType" is not compatible with the target of type $targetType.',
            rootNode,
            1);
}

class IncorrectType extends NeoError {
  IncorrectType(SyntaxNode rootNode, String expected, String actual)
      : super._('Incorrect type',
            'Expected type "$expected", but got "$actual".', rootNode, 1);
}

class MultiAssignment extends NeoError {
  MultiAssignment(SyntaxNode rootNode)
      : super._('Multi assignment',
            'Cannot assign to the same wire more than once.', rootNode, 1);
}

class SelectOutOfBounds extends NeoError {
  SelectOutOfBounds(SyntaxNode rootNode, int index, int width)
      : super._(
            'Select out of bounds',
            'Select index $index is out of bounds for width $width.',
            rootNode,
            1);
}

class DuplicateOutput extends NeoError {
  DuplicateOutput(LogicIO rootNode)
      : super._(
            'Duplicate output',
            'Output ${rootNode.name} is already defined in this module.',
            rootNode,
            1);
}

class DuplicateInput extends NeoError {
  DuplicateInput(LogicIO rootNode)
      : super._(
            'Duplicate input',
            'Input ${rootNode.name} is already defined in this module.',
            rootNode,
            1);
}

class DuplicateLogic extends NeoError {
  DuplicateLogic(LogicDeclarationStatement rootNode)
      : super._(
            'Duplicate logic',
            'Logic ${rootNode.name} is already defined in this context.',
            rootNode,
            1);
}

class IndexNotSupported extends NeoError {
  IndexNotSupported(SyntaxNode rootNode, String type)
      : super._('Index not supported',
            'Indexing is not supported for type $type.', rootNode, 1);
}

class IndexOutOfBounds extends NeoError {
  IndexOutOfBounds(SyntaxNode rootNode, int index)
      : super._('Index out of bounds', 'Index $index is out of bounds.',
            rootNode, 1);
}

class FieldAccessNotSupported extends NeoError {
  FieldAccessNotSupported(SyntaxNode rootNode)
      : super._('Field access not supported',
            'Field access is not supported for this value.', rootNode, 1);
}

class UnexpectedNonIdentifier extends NeoError {
  UnexpectedNonIdentifier(SyntaxNode rootNode)
      : super._(
            'Unexpected non-identifier',
            'Expected an identifier or element/field access, but got ${rootNode.runtimeType}.',
            rootNode,
            1);
}

class NonAssignmentExpression extends NeoError {
  NonAssignmentExpression(SyntaxNode rootNode)
      : super._(
            'Non-assignment expression following assign keyword',
            'Expected an assignment expression, but got ${rootNode.runtimeType}.',
            rootNode,
            1);
}

class InvalidCast extends NeoError {
  InvalidCast(SyntaxNode rootNode, String from, String to)
      : super._('Invalid cast', 'Cannot cast from type $from to type $to.',
            rootNode, 1);
}

class TruncatedConstant extends NeoError {
  TruncatedConstant(SyntaxNode rootNode, int width)
      : super._('Truncated constant',
            'Constant value is too large for width $width.', rootNode, 2);
}

class UnconnectedModuleInput extends NeoError {
  UnconnectedModuleInput(ModuleInstantiationStatement rootNode, String input)
      : super._(
            'Unconnected module input',
            'Input "$input" of module instance "${rootNode.name}" is not connected.',
            rootNode,
            1);
}

class UnexpectedNonLogic extends NeoError {
  UnexpectedNonLogic(SyntaxNode rootNode, String actual)
      : super._('Unexpected non-logic value',
            'Expected a logic value but instead got $actual.', rootNode, 1);
}

class NotAType extends NeoError {
  NotAType(SyntaxNode rootNode)
      : super._('Not a type', 'Expected a type here.', rootNode, 1);
}

class IncompatibleCase extends NeoError {
  IncompatibleCase(SyntaxNode rootNode, String caseType, String inputType)
      : super._(
            'Incompatible case',
            'This case type "$caseType" is not comparable with the case input type "$inputType".',
            rootNode,
            1);
}

class UnknownField extends NeoError {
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
            'The field "${field.value}" does not exist on $structName.',
            field,
            1);
}

/// A problem resolving an import or binding a top-level name. The specific
/// kind (missing module, private import, duplicate name, ...) and its details
/// are in [issue]; see [ScopeIssue] for why these share one class.
class ScopeError extends NeoError {
  final ScopeIssue issue;

  ScopeError(this.issue)
      : super._(issue.title, issue.message, issue.node, 1);
}

class ArgumentCountMistmatch extends NeoError {
  ArgumentCountMistmatch(SyntaxNode rootNode, int expected, int actual)
      : super._('Argument count mismatch',
            'Expected $expected arguments, but got $actual.', rootNode, 1);
}

class ArgumentInvariantError extends NeoError {
  ArgumentInvariantError(SyntaxNode rootNode, String message)
      : super._('Argument invariant error', message, rootNode, 1);
}

class MissingGenericTypeArg extends NeoError {
  MissingGenericTypeArg(SyntaxNode rootNode, String arg)
      : super._('Missing generic type argument',
            'Missing generic type argument "$arg".', rootNode, 1);
}

class IoDeclaredInLogicBlock extends NeoError {
  IoDeclaredInLogicBlock(SyntaxNode rootNode)
      : super._(
            'I/O declared in logic block',
            'I/O cannot be declared in a logic block, only in the module scope.',
            rootNode,
            1);
}

class DuplicateInterfacePort extends NeoError {
  DuplicateInterfacePort(SyntaxNode rootNode, String name)
      : super._('Duplicate interface port',
            'Port $name is already defined in this interface.', rootNode, 1);
}

class ConnectInterfacesSameDirection extends NeoError {
  ConnectInterfacesSameDirection(SyntaxNode rootNode)
      : super._(
            'Connection of interfaces that are same direction',
            'A conusmer and provider must be connected, not two of the same.',
            rootNode,
            1);
}

class InvalidBitString extends NeoError {
  InvalidBitString(SyntaxNode rootNode)
      : super._('Invalid bit string', 'Bit string must only contain 0s and 1s.',
            rootNode, 1);
}

class MultipleDefaultCases extends NeoError {
  MultipleDefaultCases(SyntaxNode rootNode)
      : super._(
            'Multiple default cases',
            'Only one default case is allowed in a case statement.',
            rootNode,
            1);
}

class UnionVariantNoData extends NeoError {
  UnionVariantNoData(SyntaxNode rootNode, String variant)
      : super._(
            'Union variant "$variant" does not have associated data.',
            'Union variants without data should not have parenthesis in match cases.',
            rootNode,
            1);
}

class CannotInfer extends NeoError {
  CannotInfer(SyntaxNode rootNode, String type)
      : super._(
            'Cannot infer $type type in construction',
            'Provide the $type type before the "." in this expression.',
            rootNode,
            1);
}
