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

  void attemptAssign(LogicVal target, LogicVal value, SyntaxNode node) {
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
        final type =
            resolveBasicExpression<LTVal>(errors, _modScope, statement.type);
        if (type == null) {
          // This prevents additional errors
          _modScope[statement.name] = Invalid();
        } else {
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
                  final value = resolveBasicExpression<LogicVal>(
                      errors, _modScope, statement.value!);
                  if (value != null) {
                    attemptAssign(output, value, statement);
                  }
                }

                io[statement.name] = output;
              }
            case VarClass.logic:
              if (_modScope.containsKey(statement.name)) {
                errors.add(DuplicateLogic(statement));
              } else {
                final newWire = type.instantiate(statement.name);
                if (statement.value != null) {
                  final value = resolveBasicExpression<LogicVal>(
                      errors, _modScope, statement.value!);
                  if (value != null) {
                    attemptAssign(newWire, value, statement);
                  }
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
              final target = resolveBasicExpression<LogicVal>(
                  errors, _modScope, exp.target);
              final value = resolveBasicExpression<LogicVal>(
                  errors, _modScope, exp.value);
              if (target != null && value != null) {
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
                final clock = resolveBasicExpression<Clock>(
                    errors, _modScope, statement.clock!);
                if (clock != null) {
                  Sequential(clock.logic, [assignments]);
                }
              } else {
                errors.add(SequentialMissingClock(statement));
              }
            }
        }

      case ModuleInstantiationStatement():
        // TODO: module instantiation statement could be generalized to be same as interface or any meta var declaration
        final moduleInstance = resolveBasicExpression<ModuleInstanceVal>(
            errors, _modScope, statement.instantiation);

        if (moduleInstance != null) {
          _modScope[statement.name] = moduleInstance;
        }

      case InterfaceInstantiationStatement():
        final interfaceInstantiationFn =
            resolveBasicExpression<InterfaceReferenceVal>(
                errors, _modScope, statement.type);
        if (interfaceInstantiationFn != null) {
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
        final target =
            resolveBasicExpression<LogicVal>(errors, logicScope, exp.target);
        if (target == null) {
          return ConditionalGroup([]);
        }
        if (target.logic.srcConnection != null) {
          errors.add(MultiAssignment(exp));
          return ConditionalGroup([]);
        }
        // We recurse to support complex expressions like if&case returning a value
        return _computeConditionalAssignments(logicScope, exp.value, target);
      case BlockExpression():
        final assignments = <Conditional>[];
        final newScope = Map.of(logicScope);
        for (var statement in exp.statements) {
          switch (statement) {
            case ExpressionStatement():
              assignments.add(_computeConditionalAssignments(
                  newScope, statement.expression, null));
            case LogicStatement():
              errors.add(NestedLogicBlock(statement));
            case InterfaceInstantiationStatement():
              errors.add(IoDeclaredInLogicBlock(statement));
            case ModuleInstantiationStatement():
              throw "Module instantiation not yet supported in a block";
            case LogicDeclarationStatement():
              if (statement.varClass != VarClass.logic) {
                errors.add(IoDeclaredInLogicBlock(statement));
                break;
              }
              final type = resolveBasicExpression<LTVal>(
                  errors, newScope, statement.type);
              if (type != null) {
                final newWire = type.instantiate(statement.name);
                if (statement.value != null) {
                  assignments.add(_computeConditionalAssignments(
                      newScope, statement.value!, newWire));
                }
                newScope[statement.name] = newWire;
              }
          }
        }
        if (exp.returnExpression != null) {
          assignments.add(_computeConditionalAssignments(
              newScope, exp.returnExpression!, ret));
        }
        return ConditionalGroup(assignments);
      case IfExpression():
        final condition = resolveLogicExpression(
            errors, logicScope, exp.condition, LogicBitsType(1));

        if (condition == null) {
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
        var switchExp =
            resolveBasicExpression<LogicVal>(errors, logicScope, exp.exp);

        if (switchExp == null) {
          return ConditionalGroup([]);
        }

        List<Conditional>? defaultCase;

        CaseItem? caseMap((Expression, Expression) c) {
          final (cond, val) = c;

          if (cond is IdentifierExpression && cond.value == "_") {
            if (defaultCase != null) {
              errors.add(MultipleDefaultCases(cond));
            } else {
              defaultCase = [
                _computeConditionalAssignments(logicScope, val, ret)
              ];
            }
            return null;
          }

          final condition = resolveLogicExpression(
              errors, logicScope, cond, switchExp.logicType);
          if (condition == null) {
            return null;
          }
          final value = _computeConditionalAssignments(logicScope, val, ret);
          return CaseItem(condition.logic, [value]);
        }
        final cases = exp.cases.map(caseMap).nonNulls.toList();

        return Case(switchExp.logic, cases, defaultItem: defaultCase);
      case MatchExpression():
        var switchExp =
            resolveBasicExpression<UnionInstance>(errors, logicScope, exp.exp);
        if (switchExp == null) {
          return ConditionalGroup([]);
        }

        List<Conditional>? defaultCase;

        CaseItem? caseMap((Expression, IdentifierExpression?, Expression) c) {
          final (cond, dataName, val) = c;

          if (cond is IdentifierExpression && cond.value == "_") {
            if (defaultCase != null) {
              errors.add(MultipleDefaultCases(cond));
            } else {
              defaultCase = [
                _computeConditionalAssignments(logicScope, val, ret)
              ];
            }
            return null;
          }

          final condition =
              resolveBasicExpression<UnionVarientVar>(errors, logicScope, cond);
          if (condition == null) {
            return null;
          }

          VariableScope newScope = logicScope;
          if (dataName != null) {
            if (condition.dataType == null) {
              errors.add(UnionVariantNoData(dataName, condition.variantName));
              return null;
            }
            // TODO: generated wire names can get really ugly here, needs work
            final data = condition.dataType!.instantiateFromLogic(
                switchExp.dataLogic.slice(condition.dataType!.width - 1, 0));
            newScope = Map.of(logicScope)..[dataName.value] = data;
          }

          final value = _computeConditionalAssignments(newScope, val, ret);
          return CaseItem(
              Const(condition.tagVal, width: condition.base.tagWidth), [value]);
        }
        final cases = exp.cases.map(caseMap).nonNulls.toList();

        return Case(switchExp.tagLogic, cases, defaultItem: defaultCase);
      case _:
        if (ret == null) {
          errors.add(UnexpectedReturn(exp));
          return ConditionalGroup([]);
        } else {
          // Simple expressions can just be resolved to a logic value
          var val = resolveBasicExpression<LogicVal>(errors, logicScope, exp);
          if (val == null) {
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
