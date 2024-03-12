import 'dart:io';

import 'package:flr/src/error.dart';
import 'package:flr/src/variables.dart';
import 'package:flr/src/util.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

typedef VariableScope = Map<String, IdentifierTarget>;

class FlrCompiler {
  final Uri entryUri;

  // For LSP, we want to be able to pass in the contents of the file directly
  final _contentOverrides = <Uri, String>{};
  final _files = <Uri, VariableScope>{};

  FlrCompiler(this.entryUri);

  void overrideFileContents(Uri uri, String contents) {
    _contentOverrides[uri] = contents;
  }

  (List<ParseError>, List<FlrError>, VariableScope) compileFile(Uri uri) {
    String contents;
    if (_contentOverrides.containsKey(uri)) {
      contents = _contentOverrides[uri]!;
    } else {
      contents = File(uri.toFilePath()).readAsStringSync();
    }

    final instantiationErrors = <FlrError>[];
    final fileScope = VariableScope();

    final (parseErrors, parsedItems) = parseFile(contents, uri);
    for (final parsedItem in parsedItems.values) {
      switch (parsedItem) {
        case ParsedEnum():
          fileScope[parsedItem.name] = EnumReferenceVar(parsedItem);
        case ParsedStruct():
          final (errors_, struct) =
              StructReferenceVar.fromParsed(parsedItem, fileScope);
          instantiationErrors.addAll(errors_);
          if (struct != null) {
            fileScope[parsedItem.name] = struct;
          }
        case ParsedModule():
          // TODO: duplicate names
          fileScope[parsedItem.name] =
              ModuleReferenceVar(parsedItem, fileScope);
        case ParsedImportStatement():
          // TODO: absolute paths should resolve relative to entry
          final importUri = uri.resolve(parsedItem.path);
          if (!_files.containsKey(importUri)) {
            final (parseErrors_, instantiationErrors_, fileScope) =
                compileFile(importUri);

            // TODO: is this the best way to handle nested errors?
            // A class-level error list could be better.
            parseErrors.addAll(parseErrors_);
            instantiationErrors.addAll(instantiationErrors_);

            _files[importUri] = fileScope;
          }

          final availableImports = _files[importUri]!;

          for (final entry in parsedItem.imports.entries) {
            final import = entry.key;
            final alias = entry.value.value;
            if (fileScope.containsKey(alias)) {
              // TODO: duplicate names
            } else {
              final toImport = availableImports[import.value];
              if (toImport == null) {
                instantiationErrors
                    .add(UnknownImport(import, importUri.toString()));
              } else {
                fileScope[alias] = toImport;
              }
            }
          }
      }
    }

    return (parseErrors, instantiationErrors, fileScope);
  }

  Future<(List<ParseError>, List<FlrError>, List<ModuleInstance>)> run() async {
    final topModules = <ModuleInstance>[];

    final (parseErrors, instantiationErrors, fileScope) = compileFile(entryUri);

    // We build the modules after scanning the whole file to allow for forward references
    for (final parsedItem in fileScope.values) {
      if (parsedItem is ModuleReferenceVar) {
        if (parsedItem.module.isTop) {
          var (errors, mod) =
              ModuleInstance.fromParsed(parsedItem.module, fileScope);

          instantiationErrors.addAll(errors);

          if (errors.isEmpty) {
            await mod.build();
            topModules.add(mod);
          }
        }
      }
    }

    return (parseErrors, instantiationErrors, topModules);
  }
}

// TODO: this should probably be in a separate file
class ModuleInstance extends Module {
  final VariableScope _modScope;
  final Map<String, HardwareVar> io = {};
  final ParsedModule parsedModule;
  final errors = <FlrError>[];

  static (List<FlrError>, ModuleInstance) fromParsed(
      ParsedModule parsedModule, VariableScope fileScope) {
    final mod = ModuleInstance._(parsedModule, fileScope);
    final errors = mod._flrBuild();
    return (errors, mod);
  }

  ModuleInstance._(this.parsedModule, VariableScope fileScope)
      : _modScope = Map.of(fileScope),
        super(name: parsedModule.name, definitionName: parsedModule.name);

  List<FlrError> _flrBuild() {
    for (var statement in parsedModule.statements) {
      _resolveTopLevelStatement(statement);
    }

    // Check for module instances with unconnected inputs
    // TODO: extend to detect any undriven wires
    for (final val in _modScope.values) {
      if (val is ModuleInstanceVar) {
        for (final input in val.module.inputs.values) {
          // The connection is nested because of the intermediate unnamed wire
          if (input.srcConnection?.srcConnection == null) {
            errors.add(
                UnconnectedModuleInput(val.instantiationStatement, input.name));
          }
        }
      }
    }
    return errors;
  }

  @override
  Future<void> build() async {
    if (errors.isNotEmpty) {
      throw "Cannot build when module has errors";
    }
    await super.build();
  }

  HardwareVar _getLogicFromScope(VariableScope scope, Expression exp) {
    final toRet = _getFromScope(scope, exp);
    if (toRet is HardwareVar) {
      return toRet;
    } else {
      errors.add(UnexpectedNonLogic(exp, toRet.toString()));
      return Invalid();
    }
  }

  IdentifierTarget _getFromScope(VariableScope scope, Expression exp) {
    switch (exp) {
      case IdentifierExpression():
        if (scope.containsKey(exp.value)) {
          return scope[exp.value]!;
        } else {
          errors.add(UnknownIdentifier(exp));
          return Invalid();
        }
      case IndexExpression():
        final base = _getLogicFromScope(scope, exp.base);

        final index = exp.index;
        if (index is! NumberExpression) {
          errors.add(NonConstIndex(exp));
          return Invalid();
        }

        if (base is Invalid) {
          return Invalid();
        } else {
          try {
            return base.index(index.value);
          } on IndexFailureReason catch (reason) {
            switch (reason) {
              case IndexFailureReason.notArray:
                errors.add(IndexNotSupported(exp, base.typeString()));
              case IndexFailureReason.outOfBounds:
                errors.add(IndexOutOfBounds(exp, index.value));
            }
            return Invalid();
          }
        }
      case FieldAccessExpression():
        final base = _getFromScope(scope, exp.base);
        switch (base) {
          case Invalid():
            return Invalid();
          case ModuleInstanceVar():
            final ret = base.module.io[exp.field];
            if (ret == null) {
              errors.add(UnknownPort(exp));
              return Invalid();
            }
            return ret;
          case EnumReferenceVar():
            final val = base.enumNode.values[exp.field];
            if (val == null) {
              errors.add(UnknownEnumValue(exp));
              return Invalid();
            }
            return EnumVal.makeInstance(base, val);
          case StructInstance():
            final field = base.structRef.fields[exp.field];
            if (field == null) {
              errors.add(UnknownField(exp));
              return Invalid();
            }
            final val = base.logic.elements[field.$1];
            return field.$2.cloneTypeWithLogic(val);
          case HardwareVar() || ModuleReferenceVar() || StructReferenceVar():
            errors.add(FieldAccessNotSupported(exp));
            return Invalid();
        }
      default:
        errors.add(UnexpectedNonIdentifier(exp));
        return Invalid();
    }
  }

  void attemptAssign(HardwareVar target, HardwareVar value, SyntaxNode node) {
    if (target.logic.srcConnection != null) {
      errors.add(MultiAssignment(node));
    } else if (!target.assignFrom(value)) {
      errors.add(IncompatibleAssignment(
          node, value.typeString(), target.typeString()));
    }
  }

  void _resolveTopLevelStatement(Statement statement) {
    switch (statement) {
      case DeclarationStatement():
        final (errors_, newWire) = resolveType(
            statement.type,
            // Inputs shouldn't be named here as they generate another wire and we want the original to be transparent
            statement.varClass == VarClass.input ? null : statement.name,
            _modScope);
        errors.addAll(errors_);
        if (newWire != null) {
          switch (statement.varClass) {
            case VarClass.input:
              if (statement.value != null) {
                errors.add(InputWithValue(statement));
              }

              final name = Naming.chooseName(statement.name, null);
              if (tryInput(name) != null) {
                errors.add(DuplicateInput(statement));
              } else {
                // TODO: how to handle name conflicts?
                _modScope[statement.name] = newWire.makeInput(this, name);
                io[statement.name] = newWire;
              }
            case VarClass.output:
              if (tryOutput(newWire.name!) != null) {
                errors.add(DuplicateOutput(statement));
              } else {
                final output = newWire.makeOutput(this);
                _modScope[statement.name] = output;
                if (statement.value != null) {
                  final value =
                      _resolveBasicExpression(_modScope, statement.value!);
                  attemptAssign(output, value, statement);
                }

                io[statement.name] = output;
              }
            case VarClass.logic:
              if (_modScope.containsKey(statement.name)) {
                errors.add(DuplicateLogic(statement));
              } else {
                if (statement.value != null) {
                  final value =
                      _resolveBasicExpression(_modScope, statement.value!);
                  attemptAssign(newWire, value, statement);
                }
                _modScope[statement.name] = newWire;
              }
          }
        }

      case LogicStatement():
        switch (statement.type) {
          case LogicType.staticAssign:
            // TODO: We could support block assignments
            if (statement.exp is! AssignmentExpression) {
              errors.add(NonAssignmentExpression(statement.exp));
            } else {
              final exp = statement.exp as AssignmentExpression;
              final target = _getLogicFromScope(_modScope, exp.target);
              final value = _resolveBasicExpression(_modScope, exp.value);
              attemptAssign(target, value, statement);
            }
          case LogicType.comb || LogicType.sequential:
            final assignments =
                _computeConditionalAssignments(_modScope, statement.exp, null);
            if (statement.type == LogicType.comb) {
              Combinational([assignments]);
            } else {
              assert(statement.type == LogicType.sequential); // Unreachable
              if (statement.clock != null) {
                final clock = _getLogicFromScope(_modScope, statement.clock!);
                if (clock is Clock) {
                  Sequential(clock.logic, [assignments]);
                } else if (clock is! Invalid) {
                  errors.add(IncorrectType(
                      statement.clock!, "clock", clock.typeString()));
                }
              } else {
                errors.add(SequentialMissingClock(statement));
              }
            }
        }

      case ModuleInstantiationStatement():
        final modRef = _modScope[statement.moduleName];
        if (modRef == null) {
          errors.add(UnknownModule(statement));
        } else if (modRef is! ModuleReferenceVar) {
          errors.add(UnexpectedNonModule(
              statement, statement.moduleName, modRef.runtimeType.toString()));
        } else {
          final (instantiateErrors, mod) = modRef.instantiate();
          errors.addAll(instantiateErrors);
          if (instantiateErrors.isEmpty) {
            _modScope[statement.name] = ModuleInstanceVar(mod, statement);
          }
        }

      case ExpressionStatement():
        errors.add(TopLevelExpression(statement));
    }
  }

  Conditional _computeConditionalAssignments(
      VariableScope logicScope, Expression exp, HardwareVar? ret) {
    switch (exp) {
      case AssignmentExpression():
        final target = _getLogicFromScope(logicScope, exp.target);
        if (target.logic.srcConnection != null) {
          errors.add(MultiAssignment(exp));
          return ConditionalGroup([]);
        }
        // We recurse to support complex expressions like if&case returning a value
        return _computeConditionalAssignments(logicScope, exp.value, target);
      case BlockExpression():
        var assignments = <Conditional>[];
        for (var statement in exp.statements) {
          switch (statement) {
            case ExpressionStatement():
              assignments.add(_computeConditionalAssignments(
                  logicScope, statement.expression, null));
            case LogicStatement():
              errors.add(NestedLogicBlock(statement));
            case ModuleInstantiationStatement():
              throw "Module instantiation not yet supported in a block";
            case DeclarationStatement():
              throw "Declaration statements not yet supported in a block";
          }
        }
        if (exp.returnExpression != null) {
          assignments.add(_computeConditionalAssignments(
              logicScope, exp.returnExpression!, ret));
        }
        return ConditionalGroup(assignments);
      case IfExpression():
        final condition = Bits(1);
        final conditionVal = _resolveBasicExpression(logicScope, exp.condition);

        if (!condition.assignFrom(conditionVal)) {
          errors.add(IncorrectType(
              exp.condition, "bits{1}", conditionVal.typeString()));
        }
        return If(condition.logic,
            then: [
              _computeConditionalAssignments(logicScope, exp.trueBranch, ret)
            ],
            orElse: exp.falseBranch != null
                ? [
                    _computeConditionalAssignments(
                        logicScope, exp.falseBranch!, ret)
                  ]
                : null);
      case CaseExpression():
        var switchExp = _resolveBasicExpression(logicScope, exp.exp);

        CaseItem? caseMap((Expression, Expression) c) {
          final condition = _resolveBasicExpression(logicScope, c.$1);
          if (!switchExp.canAssignFrom(condition)) {
            errors.add(IncompatibleCase(
                c.$1, condition.typeString(), switchExp.typeString()));
            return null;
          }
          final value = _computeConditionalAssignments(logicScope, c.$2, ret);
          return CaseItem(condition.logic, [value]);
        }
        final cases = exp.cases.map(caseMap).nonNulls.toList();

        return Case(switchExp.logic, cases);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return ConditionalGroup([]);
        } else {
          // Simple expressions can just be resolved to a logic value
          var val = _resolveBasicExpression(logicScope, exp);
          final cAssign = ret.conditionalAssignFrom(val);
          if (cAssign == null) {
            errors.add(IncompatibleAssignment(
                exp, val.typeString(), ret.typeString()));
            return ConditionalGroup([]);
          } else {
            return cAssign;
          }
        }
    }
  }

  HardwareVar _resolveBasicExpression(
      VariableScope logicScope, Expression exp) {
    switch (exp) {
      case NumberExpression():
        final logic = Const(exp.value,
            width: (exp.width == -1 ? log2Ceil(exp.value) : exp.width));
        if (log2Ceil(exp.value) > logic.width) {
          errors.add(TruncatedConstant(exp, logic.width));
        }
        return Int.fromLogic(logic);
      case BitStringExpression():
        final logic = Const(LogicValue.ofString(exp.value));
        return Int.fromLogic(logic);
      case IdentifierExpression() ||
            IndexExpression() ||
            FieldAccessExpression():
        return _getLogicFromScope(logicScope, exp);
      case CastExpression():
        final value = _resolveBasicExpression(logicScope, exp.exp);
        final (errors_, desiredType) = resolveType(exp.type, "", _modScope);
        errors.addAll(errors_);
        if (desiredType == null) {
          return Invalid();
        } else {
          final casted = value.castTo(desiredType);
          if (casted == null) {
            errors.add(
                InvalidCast(exp, value.typeString(), desiredType.typeString()));
            return Invalid();
          } else {
            return casted;
          }
        }
      case OperatorExpression():
        final op = exp.operator;
        final left = _resolveBasicExpression(logicScope, exp.left);

        // Repeat is special because rhs must be a constant expression
        if (op == Operator.repeat) {
          if (exp.right is! NumberExpression) {
            errors.add(NonConstRepeat(exp.right));
            return Invalid();
          }
          final right = exp.right as NumberExpression;
          if (left is Bits) {
            return left.cloneTypeWithLogic(left.logic.replicate(right.value));
          } else {
            errors.add(UnsupportedOperator(exp, "#*", left.typeString(), null));
            return Invalid();
          }
        }

        final right = _resolveBasicExpression(logicScope, exp.right);
        HardwareVar? opResult =
            left.operation(op, right) ?? right.operation(op, left);

        if (opResult != null) {
          return opResult;
        } else {
          errors.add(UnsupportedOperator(exp, operatorSymbols[exp.operator]!,
              left.typeString(), right.typeString()));
          return Invalid();
        }
      case UnaryOperatorExpression():
        final op = exp.operator;
        final expVal = _resolveBasicExpression(logicScope, exp.exp);
        final opResult = expVal.unaryOperation(op);
        if (opResult != null) {
          return opResult;
        } else {
          errors.add(UnsupportedOperator(
              exp, operatorSymbols[exp.operator]!, expVal.typeString(), null));
          return Invalid();
        }
      case SelectExpression():
        final value = _resolveBasicExpression(logicScope, exp.value);
        if (value is Bits) {
          final toSwizzle = <Logic>[];
          for (final r in exp.selections) {
            if (r.$1 >= value.logic.width) {
              errors.add(SelectOutOfBounds(exp, r.$1, value.logic.width));
              return Invalid();
            } else if (r.$2 != null && r.$2! >= value.logic.width) {
              errors.add(SelectOutOfBounds(exp, r.$2!, value.logic.width));
              return Invalid();
            } else if (r.$2 != null) {
              toSwizzle.add(value.logic.slice(r.$1, r.$2!));
            } else {
              toSwizzle.add(value.logic[r.$1]);
            }
          }

          if (value is Int) {
            return Int.fromLogic(toSwizzle.swizzle());
          } else {
            return Bits.fromLogic(toSwizzle.swizzle());
          }
        } else {
          errors.add(SelectNotSupported(exp, value.typeString()));
          return Invalid();
        }

      case TernaryExpression():
        final condition = Bits(1);
        final conditionVal = _resolveBasicExpression(logicScope, exp.condition);
        final trueValue = _resolveBasicExpression(logicScope, exp.trueValue);
        final falseValue = _resolveBasicExpression(logicScope, exp.falseValue);
        if (!condition.assignFrom(conditionVal)) {
          errors.add(IncorrectType(
              exp.condition, "bits{1}", conditionVal.typeString()));
          return Invalid();
        } else if (trueValue is Invalid || falseValue is Invalid) {
          return Invalid();
        } else if (trueValue.typeString() != falseValue.typeString()) {
          errors.add(DifferentTypeMux(
              exp, trueValue.typeString(), falseValue.typeString()));
          return Invalid();
        } else {
          final muxed = mux(condition.logic, trueValue.logic, falseValue.logic);
          return trueValue.cloneTypeWithLogic(muxed);
        }
      case AssignmentExpression() ||
            IfExpression() ||
            CaseExpression() ||
            BlockExpression():
        errors.add(IllegalComplexExpression(exp));
        return Invalid();
      case InvalidExpression():
        return Invalid();
    }
  }
}
