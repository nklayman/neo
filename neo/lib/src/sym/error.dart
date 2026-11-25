import 'package:neo/src/diagnostic_format.dart';
import 'package:neo/src/import_resolution.dart' show ScopeIssue;
import 'package:neo/src/sym/entity.dart';
import 'package:neo_parser/neo_parser.dart';

sealed class NeoSymError {
  const NeoSymError._(this.title, this.message, this.rootNode, this.severity);

  final String title;
  final String message;
  final SyntaxNode rootNode;
  final int severity;

  /// Whether this diagnostic should fail a build (LSP severity 1).
  bool get isError => severity == 1;

  String printable() =>
      formatDiagnostic(title, message, rootNode.span, severity);
}

class NonAssignable extends NeoSymError {
  NonAssignable(SyntaxNode rootNode, String? name)
      : super._(
            'Logic ${name != null ? '"$name" ' : ""}is not assignable',
            'It may be an input or a value derived from an equation',
            rootNode,
            1);
}

class DuplicateLogic extends NeoSymError {
  DuplicateLogic(
      LogicDeclarationStatement newDeclaration, SyntaxNode? prevDeclaration)
      : super._(
            'Logic ${newDeclaration.name} is already defined in this context.',
            'It was previously defined ${prevDeclaration == null ? "internally" : "here: ${prevDeclaration.span.message("")}"}',
            newDeclaration,
            1);
}

class DuplicateIO extends NeoSymError {
  DuplicateIO(LogicIO newDeclaration, SyntaxNode? prevDeclaration)
      : super._(
            'Logic ${newDeclaration.name} is already defined in this context.',
            'It was previously defined ${prevDeclaration == null ? "internally" : "here: ${prevDeclaration.span.message("")}"}',
            newDeclaration,
            1);
}

// This should probably Invalid rather than Incorrect, as there could be multiple correct types
class IncorrectMetaType extends NeoSymError {
  IncorrectMetaType(SyntaxNode rootNode, String expected, String actual)
      : super._('Incorrect type',
            'Expected type "$expected", but got "$actual".', rootNode, 1);
}

class IncorrectLogicType extends NeoSymError {
  IncorrectLogicType(
    SyntaxNode rootNode,
    String expected,
    String actual,
  ) : super._('Incorrect logic type',
            'Expected type "$expected", but got "$actual".', rootNode, 1);
}

class MultiAssignment extends NeoSymError {
  MultiAssignment(SyntaxNode rootNode, String? name)
      : super._(
            'Multi assignment',
            'Logic value ${name == null ? "" : "\"$name\" "}may have already been assigned.',
            rootNode,
            1);
}

class ArgumentCountMistmatch extends NeoSymError {
  ArgumentCountMistmatch(SyntaxNode rootNode, int expected, int actual)
      : super._('Argument count mismatch',
            'Expected $expected arguments, but got $actual.', rootNode, 1);
}

class ArgumentInvariantError extends NeoSymError {
  ArgumentInvariantError(SyntaxNode rootNode, String message)
      : super._('Argument invariant error', message, rootNode, 1);
}

class UnknownIdentifier extends NeoSymError {
  UnknownIdentifier(IdentifierExpression rootNode)
      : super._('Unknown identifier',
            'Could not find the identifier "${rootNode.value}".', rootNode, 1);
}

class UnsupportedOperator extends NeoSymError {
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

class PossibleTruncatedConstant extends NeoSymError {
  PossibleTruncatedConstant(NumberExpression rootNode)
      : super._(
            'Possible truncated constant',
            'The constant value ${rootNode.value} may be truncated to fit width of ${rootNode.width!}.',
            rootNode,
            0);
}

class NonAssignmentExpression extends NeoSymError {
  NonAssignmentExpression(SyntaxNode rootNode)
      : super._(
            'Non-assignment expression following assign keyword',
            'Expected an assignment expression, but got ${rootNode.runtimeType}.',
            rootNode,
            1);
}

class UnknownField extends NeoSymError {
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

class UnboundModule extends NeoSymError {
  UnboundModule(SyntaxNode rootNode)
      : super._(
            'Unbound module instantiation',
            'Module instantiations must be directly bound to a variable.',
            rootNode,
            1);
}

class InvalidTimingError extends NeoSymError {
  InvalidTimingError(SyntaxNode rootNode, String expected, String actual)
      : super._('Invalid timing', 'Expected timing "$expected", got "$actual".',
            rootNode, 1);
}

class NestedLogicBlock extends NeoSymError {
  const NestedLogicBlock(SyntaxNode rootNode)
      : super._(
            'Nested logic block',
            'Logic blocks cannot be nested, they must be at the top level of a module',
            rootNode,
            1);
}

class UnexpectedReturn extends NeoSymError {
  const UnexpectedReturn(SyntaxNode rootNode)
      : super._(
            'Unexpected return',
            'Expression returned a value, but it was not assigned to anything',
            rootNode,
            1);
}

class InconsistentConditionalAssignments extends NeoSymError {
  const InconsistentConditionalAssignments(SyntaxNode rootNode)
      : super._(
            'Inconsistent conditional assignments',
            'All branches of a conditional must have the same set of assignments.',
            rootNode,
            1);
}

class InvalidBitString extends NeoSymError {
  InvalidBitString(SyntaxNode rootNode)
      : super._('Invalid bit string', 'Bit string must only contain 0s and 1s.',
            rootNode, 1);
}

class SelectOutOfBounds extends NeoSymError {
  SelectOutOfBounds(SyntaxNode rootNode, NatEntity index, String width)
      : super._(
            'Select out of bounds',
            'Select index $index is out of bounds for width $width.',
            rootNode,
            1);
}

class SelectNoSelections extends NeoSymError {
  const SelectNoSelections(SyntaxNode rootNode)
      : super._(
            'Select with no selections',
            'Select expressions must have at least one selection.',
            rootNode,
            1);
}

class UnknownType extends NeoSymError {
  UnknownType(IdentifierExpression typeExpression)
      : super._(
            'Unknown type',
            'Could not find the type "${typeExpression.value}".',
            typeExpression,
            1);
}

class CannotInfer extends NeoSymError {
  CannotInfer(SyntaxNode rootNode, String type)
      : super._(
            'Cannot infer $type type in construction',
            'Provide the $type type before the "." in this expression.',
            rootNode,
            1);
}

class MultipleDefaultCases extends NeoSymError {
  MultipleDefaultCases(SyntaxNode rootNode)
      : super._(
            'Multiple default cases',
            'Only one default case is allowed in a case statement.',
            rootNode,
            1);
}

class UnionVariantNoData extends NeoSymError {
  UnionVariantNoData(SyntaxNode rootNode, String variant)
      : super._(
            'Union variant "$variant" does not have associated data.',
            'Union variants without data should not have parenthesis in match cases.',
            rootNode,
            1);
}

class UnknownUnionVariant extends NeoSymError {
  UnknownUnionVariant(IdentifierExpression rootNode, LogicUnionEntity union)
      : super._(
            'Unknown union variant "${rootNode.value}"',
            'The variant "${rootNode.value}" does not exist on "${union.logicType.logicTypeString()}".',
            rootNode,
            1);
}

class StructLiteralMissingFields extends NeoSymError {
  StructLiteralMissingFields(SyntaxNode rootNode, List<String> missingFields)
      : super._(
            'Struct literal missing fields',
            'The struct literal is missing the following fields: ${missingFields.join(", ")}',
            rootNode,
            1);
}

class InvalidTopLevelExpression extends NeoSymError {
  const InvalidTopLevelExpression(SyntaxNode rootNode)
      : super._(
            'Invalid top level expression',
            'Top level expressions must be a function call, otherwise they must be in an assign, comb, or sequential block',
            rootNode,
            1);
}

class IndexNotSupported extends NeoSymError {
  IndexNotSupported(SyntaxNode rootNode, String type)
      : super._('Index not supported',
            'Indexing is not supported for type $type.', rootNode, 1);
}

class IndexOutOfBounds extends NeoSymError {
  IndexOutOfBounds(SyntaxNode rootNode, NatEntity index)
      : super._('Index out of bounds', 'Index $index may be out of bounds.',
            rootNode, 1);
}

class MissingReturn extends NeoSymError {
  const MissingReturn(SyntaxNode rootNode)
      : super._('Missing return',
            'Expression must return a value, but none was found', rootNode, 1);
}

class InvalidFunctionAssignment extends NeoSymError {
  InvalidFunctionAssignment(SyntaxNode rootNode, String logicName)
      : super._(
            'Invalid assignment',
            'Logic "$logicName" was not marked for assignment in this function',
            rootNode,
            1);
}

/// A problem resolving an import or binding a top-level name. The specific
/// kind (missing module, private import, duplicate name, ...) and its details
/// are in [issue]; see [ScopeIssue] for why these share one class.
class ScopeError extends NeoSymError {
  final ScopeIssue issue;

  ScopeError(this.issue)
      : super._(issue.title, issue.message, issue.node, 1);
}
