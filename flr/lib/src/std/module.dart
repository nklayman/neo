part of "values.dart";

class ModuleInstanceVal extends Module with MetaVal {
  @override
  final type = ModuleInstanceType();
  final VariableScope _modScope;
  final Map<String, LogicVal> io = {};
  final Map<String, InterfaceInstanceVal> interfaces = {};
  final ParsedModule parsedModule;
  final errors = <FlrError>[];

  ModuleInstanceVal(List<FlrError> errors, this.parsedModule, this._modScope)
      : super(name: parsedModule.name, definitionName: parsedModule.name) {
    // TODO: name conflicts with "connect"?
    _modScope["connect"] = InterfaceInstanceVal.makeConnectFn(this);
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

  @override
  Val? getField(String name) {
    return io[name] ?? interfaces[name];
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
        final interfaceInstantiationFn =
            resolveBasicExpression(errors, _modScope, statement.type);
        if (interfaceInstantiationFn is! InterfaceReferenceVal) {
          // TODO: add invalid entry to scope?
          errors.add(IncorrectType(statement.type, "interface",
              interfaceInstantiationFn.typeString));
          return;
        } else {
          final interfaceInstance = interfaceInstantiationFn
              .callUnchecked(errors, [this, BoolVal(statement.isConsumer)]);
          _modScope[statement.name] = interfaceInstance;
          interfaces[statement.name] = interfaceInstance;
        }

      case ExpressionStatement():
        // TODO: meta assignments are also valid top-level expressions.
        // We could also treat hardware assignments as assign blocks
        if (statement.expression is FunctionCallExpression) {
          resolveBasicExpression(errors, _modScope, statement.expression);
        } else {
          // TODO: this error message isn't quite right as we allow some
          // top-level expressions
          errors.add(TopLevelExpression(statement));
        }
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
            case InterfaceInstantiationStatement():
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

  @override
  Val? operation(Operator op, Val other) {
    return null;
  }

  @override
  Val? unaryOperation(Operator op) {
    return null;
  }
}
