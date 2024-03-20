import 'dart:io';

import 'package:flr/src/error.dart';
import 'package:flr/src/variables.dart';
import 'package:flr/src/expression_resolution.dart';
import 'package:flr_parser/flr_parser.dart';
import 'package:rohd/rohd.dart';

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
          final struct = StructReferenceVar.fromParsed(
              instantiationErrors, parsedItem, fileScope);
          fileScope[parsedItem.name] = struct;
        case ParsedInterface():
          final interface =
              InterfaceReferenceVar(instantiationErrors, parsedItem, fileScope);
          fileScope[parsedItem.name] = interface;
        case ParsedModule():
          // TODO: duplicate names
          fileScope[parsedItem.name] =
              ModuleReferenceVar(instantiationErrors, parsedItem, fileScope);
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
          var mod = parsedItem.instantiate(instantiationErrors, null, []);

          if (mod != null && mod.errors.isEmpty) {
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
  final Map<String, Var> io = {};
  final ParsedModule parsedModule;
  final errors = <FlrError>[];

  ModuleInstance(List<FlrError> errors, this.parsedModule, this._modScope)
      : super(name: parsedModule.name, definitionName: parsedModule.name) {
    final errors_ = _flrBuild();
    errors.addAll(errors_);
  }

  List<FlrError> _flrBuild() {
    for (var statement in parsedModule.statements) {
      _resolveTopLevelStatement(statement);
    }

    // Check for module instances with unconnected inputs
    // TODO: extend to detect any undriven wires

    // Disabled currently because it doesn't work right with interfaces
    // This whole thing should be redone so that it works with all wires, including interfaces and non-io things

    // for (final val in _modScope.values) {
    //   if (val is ModuleInstanceVar) {
    //     for (final input in val.module.inputs.values) {
    //       // The connection is nested because of the intermediate unnamed wire
    //       if (input.srcConnection?.srcConnection == null) {
    //         errors.add(
    //             UnconnectedModuleInput(val.instantiationStatement, input.name));
    //       }
    //     }
    //   }
    // }
    return errors;
  }

  @override
  Future<void> build() async {
    if (errors.isNotEmpty) {
      throw "Cannot build when module has errors";
    }
    await super.build();
  }

  void attemptAssign(Var target, Var value, SyntaxNode node) {
    if (target is HardwareVar) {
      if (target.logic.srcConnection != null) {
        errors.add(MultiAssignment(node));
      } else if (!target.assignFrom(value)) {
        errors.add(
            IncompatibleAssignment(node, value.typeString, target.typeString));
      }
    }
  }

  void _resolveTopLevelStatement(Statement statement) {
    switch (statement) {
      case LogicDeclarationStatement():
        final newWire = resolveType(
            errors,
            statement.type,
            // Inputs shouldn't be named here as they generate another wire and we want the original to be transparent
            statement.varClass == VarClass.input ? null : statement.name,
            _modScope);
        if (newWire != null) {
          if (newWire is! HardwareVar) {
            errors.add(UnexpectedNonLogic(statement, newWire.typeString));
            return;
          }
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
                  final value = resolveBasicExpression(
                      errors, _modScope, statement.value!);
                  attemptAssign(output, value, statement);
                }

                io[statement.name] = output;
              }
            case VarClass.logic:
              if (_modScope.containsKey(statement.name)) {
                errors.add(DuplicateLogic(statement));
              } else {
                if (statement.value != null) {
                  final value = resolveBasicExpression(
                      errors, _modScope, statement.value!);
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
              final target = getLogicFromScope(errors, _modScope, exp.target);
              final value =
                  resolveBasicExpression(errors, _modScope, exp.value);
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
                final clock =
                    getLogicFromScope(errors, _modScope, statement.clock!);
                if (clock is Clock) {
                  Sequential(clock.logic, [assignments]);
                } else if (clock is! Invalid) {
                  errors.add(IncorrectType(
                      statement.clock!, "clock", clock.typeString));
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
          // Resolve parameters
          final parameters = statement.parameters
              .map((p) => resolveBasicExpression(errors, _modScope, p.$2))
              .toList();

          final mod = modRef.instantiate(errors, statement, parameters);
          if (mod != null) {
            _modScope[statement.name] = ModuleInstanceVar(mod, statement);
          }
        }

      case InterfaceInstantiationStatement():
        final interface = _modScope[statement.type.name];
        if (interface == null) {
          errors.add(UnknownType(statement.type));
          break;
        }
        if (interface is! InterfaceReferenceVar) {
          // TODO: correct actual type string, toString() will not return correct description
          errors.add(
              IncorrectType(statement.type, "interface", interface.toString()));
          break;
        }
        final interfaceInstance =
            interface.instantiate(errors, statement, this, _modScope);
        _modScope[statement.name] = interfaceInstance;
        io[statement.name] = interfaceInstance;

      case InterfaceConnectStatement():
        final src = getVarFromScope(errors, _modScope, statement.src);
        final dst = getVarFromScope(errors, _modScope, statement.dst);
        if (src is! Invalid && dst is! Invalid) {
          if (src is InterfaceInstance && dst is InterfaceInstance) {
            src.connectTo(this, dst);
          } else {
            if (src is! InterfaceInstance) {
              errors.add(
                  IncorrectType(statement.src, "interface", src.typeString));
            }
            if (dst is! InterfaceInstance) {
              errors.add(
                  IncorrectType(statement.dst, "interface", dst.typeString));
            }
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
        final target = getLogicFromScope(errors, logicScope, exp.target);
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
            case InterfaceInstantiationStatement() ||
                  InterfaceConnectStatement():
              errors.add(IoDeclaredInLogicBlock(statement));
            case ModuleInstantiationStatement():
              throw "Module instantiation not yet supported in a block";
            case LogicDeclarationStatement():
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
        final conditionVal =
            resolveBasicExpression(errors, logicScope, exp.condition);

        if (!condition.assignFrom(conditionVal)) {
          errors.add(
              IncorrectType(exp.condition, "bits{1}", conditionVal.typeString));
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
        var switchExp = resolveBasicExpression(errors, logicScope, exp.exp);

        CaseItem? caseMap((Expression, Expression) c) {
          final condition = resolveBasicExpression(errors, logicScope, c.$1);
          if (condition is! HardwareVar) {
            errors.add(UnexpectedNonLogic(c.$1, condition.typeString));
            return null;
          }
          if (!switchExp.isTypeEquivalent(condition)) {
            errors.add(IncompatibleCase(
                c.$1, condition.typeString, switchExp.typeString));
            return null;
          }
          final value = _computeConditionalAssignments(logicScope, c.$2, ret);
          return CaseItem(condition.logic, [value]);
        }
        final cases = exp.cases.map(caseMap).nonNulls.toList();

        return Case((switchExp as HardwareVar).logic, cases);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return ConditionalGroup([]);
        } else {
          // Simple expressions can just be resolved to a logic value
          var val = resolveBasicExpression(errors, logicScope, exp);
          if (val is! HardwareVar) {
            errors.add(UnexpectedNonLogic(exp, val.typeString));
            return ConditionalGroup([]);
          }
          final cAssign = ret.conditionalAssignFrom(val);
          if (cAssign == null) {
            errors.add(
                IncompatibleAssignment(exp, val.typeString, ret.typeString));
            return ConditionalGroup([]);
          } else {
            return cAssign;
          }
        }
    }
  }
}
