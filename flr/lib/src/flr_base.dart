import 'dart:io';

import 'package:flr/src/error.dart';
import 'package:flr/src/std/default_scope.dart';
import 'package:flr/src/std/meta_types.dart';
import 'package:flr/src/std/values.dart';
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
    final fileScope = makeDefaultScope();

    final (parseErrors, parsedItems) = parseFile(contents, uri);
    for (final parsedItem in parsedItems.values) {
      switch (parsedItem) {
        case ParsedEnum():
        // fileScope[parsedItem.name] = EnumReferenceVar(parsedItem);
        case ParsedStruct():
        // final struct = StructReferenceVar.fromParsed(
        //     instantiationErrors, parsedItem, fileScope);
        // fileScope[parsedItem.name] = struct;
        case ParsedInterface():
          // final interface =
          //     InterfaceReferenceVar(instantiationErrors, parsedItem, fileScope);
          // fileScope[parsedItem.name] = interface;
          throw "Not yet implemented";
        case ParsedModule():
          final List<(String, MetaType)> parameters = [];
          bool hasInvalidParameter = false;
          for (final (name, type) in parsedItem.parameters) {
            final resolvedType = resolveMetaType(instantiationErrors, type);
            if (resolvedType == null) {
              hasInvalidParameter = true;
            } else {
              parameters.add((name, resolvedType));
            }
          }
          // TODO: duplicate names
          fileScope[parsedItem.name] = hasInvalidParameter
              ? Invalid()
              : ModuleReferenceVal(parsedItem, fileScope, parameters);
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
      if (parsedItem is ModuleReferenceVal) {
        if (parsedItem.module.isTop) {
          var mod = parsedItem.callUnchecked(instantiationErrors, []).module;

          if (mod.errors.isEmpty) {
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
  final Map<String, LogicVal> io = {};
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

  void attemptAssign(LogicVal target, Val value, SyntaxNode node) {
    if (value is Invalid) {
      return;
    }
    if (target.logic.srcConnection != null) {
      errors.add(MultiAssignment(node));
    } else if (!target.assignFrom(value)) {
      errors.add(
          IncompatibleAssignment(node, value.typeString, target.typeString));
    }
  }

  void _resolveTopLevelStatement(Statement statement) {
    switch (statement) {
      case LogicDeclarationStatement():
        final type = resolveBasicExpression(errors, _modScope, statement.type);
        if (type is Invalid) {
          // This prevents additional errors
          _modScope[statement.name] = Invalid();
        } else {
          if (type is! LTVal) {
            errors.add(IncorrectType(
                statement.type, LTType().typeString, type.typeString));
            _modScope[statement.name] = Invalid();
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
                // The initial wire has no name, but the input should be named
                final newWire = type.instantiate(null);
                // TODO: how to handle name conflicts?
                _modScope[statement.name] = newWire.makeInput(this, name);
                io[statement.name] = newWire;
              }
            case VarClass.output:
              final newWire = type.instantiate(statement.name);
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
                final newWire = type.instantiate(statement.name);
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
              final target =
                  resolveBasicExpression(errors, _modScope, exp.target);
              final value =
                  resolveBasicExpression(errors, _modScope, exp.value);
              if (target is! LogicVal) {
                errors.add(UnexpectedNonLogic(exp.target, target.typeString));
              } else {
                attemptAssign(target, value, statement);
              }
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
                    resolveBasicExpression(errors, _modScope, statement.clock!);
                if (clock is Clock) {
                  Sequential(clock.logic, [assignments]);
                } else if (clock is! Invalid) {
                  errors.add(IncorrectType(
                      statement.clock!, "Clock", clock.typeString));
                }
              } else {
                errors.add(SequentialMissingClock(statement));
              }
            }
        }

      case ModuleInstantiationStatement():
        // TODO: module instantiation statement could be generalized to be same as interface or any meta var declaration
        final moduleInstance =
            resolveBasicExpression(errors, _modScope, statement.instantiation);

        if (moduleInstance is! ModuleInstanceVal) {
          errors.add(IncorrectType(statement.instantiation,
              ModuleInstanceType().typeString, moduleInstance.typeString));
        } else {
          _modScope[statement.name] = moduleInstance;
        }

      case InterfaceInstantiationStatement():
      // final interface = _modScope[statement.type.name];
      // if (interface == null) {
      //   errors.add(UnknownType(statement.type));
      //   break;
      // }
      // if (interface is! InterfaceReferenceVar) {
      //   // TODO: correct actual type string, toString() will not return correct description
      //   errors.add(
      //       IncorrectType(statement.type, "interface", interface.toString()));
      //   break;
      // }
      // final interfaceInstance =
      //     interface.instantiate(errors, statement, this, _modScope);
      // _modScope[statement.name] = interfaceInstance;
      // io[statement.name] = interfaceInstance;

      case InterfaceConnectStatement():
        // final src = getVarFromScope(errors, _modScope, statement.src);
        // final dst = getVarFromScope(errors, _modScope, statement.dst);
        // if (src is! Invalid && dst is! Invalid) {
        //   if (src is InterfaceInstance && dst is InterfaceInstance) {
        //     src.connectTo(this, dst);
        //   } else {
        //     if (src is! InterfaceInstance) {
        //       errors.add(
        //           IncorrectType(statement.src, "interface", src.typeString));
        //     }
        //     if (dst is! InterfaceInstance) {
        //       errors.add(
        //           IncorrectType(statement.dst, "interface", dst.typeString));
        //     }
        //   }
        // }
        throw "unimplemented";

      case ExpressionStatement():
        errors.add(TopLevelExpression(statement));
    }
  }

  Conditional _computeConditionalAssignments(
      VariableScope logicScope, Expression exp, LogicVal? ret) {
    switch (exp) {
      case AssignmentExpression():
        final target = resolveBasicExpression(errors, logicScope, exp.target);
        if (target is Invalid) {
          return ConditionalGroup([]);
        }
        if (target is! LogicVal) {
          errors.add(UnexpectedNonLogic(exp.target, target.typeString));
          return ConditionalGroup([]);
        }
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
        final condition =
            resolveBasicExpression(errors, logicScope, exp.condition);

        if (condition is! LogicVal || condition.logicType != LogicBitsType(1)) {
          errors.add(IncorrectType(exp.condition, LogicBitsType(1).typeString,
              condition.typeString));
          return ConditionalGroup([]);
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
          if (switchExp is Invalid) {
            return null;
          }
          if (condition is! LogicVal) {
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

        if (switchExp is Invalid) {
          return ConditionalGroup([]);
        }

        return Case((switchExp as LogicVal).logic, cases);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return ConditionalGroup([]);
        } else {
          // Simple expressions can just be resolved to a logic value
          var val = resolveBasicExpression(errors, logicScope, exp);
          if (val is! LogicVal) {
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
