part of "values.dart";

class NeoModule extends Module {
  NeoModule({super.name, super.definitionName});
}

class ModuleInstanceVal extends Val {
  @override
  final type = ModuleInstanceType();
  final Module rohdMod;
  final VariableScope _modScope;
  final Map<String, LogicVal> io = {};
  final Map<String, InterfaceInstanceVal> interfaces = {};
  final ParsedModule parsedModule;
  late final LogicVal defaultClock;
  final errors = <NeoError>[];

  ModuleInstanceVal(List<NeoError> allErrors, this.parsedModule, this._modScope)
      : rohdMod = NeoModule(
            name: parsedModule.name, definitionName: parsedModule.name) {
    // TODO: name conflicts with "connect"?
    _modScope["connect"] = InterfaceInstanceVal.makeConnectFn(rohdMod);

    final (intern: intern, extern: extern) =
        LogicClockType().instantiateInput(rohdMod, "__defaultClock");
    defaultClock = intern;
    _modScope["Reg"] =
        NativeFnVal([("value", LogicValType(null))], LTType(), (_, args) {
      var val = args[0] as LogicVal;
      return val.logicType
          .instantiateFromLogic(Register(defaultClock.logic, val.logic).out);
    });
    io["__defaultClock"] = extern;

    for (final ioEntry in parsedModule.io) {
      switch (ioEntry) {
        case LogicIO():
          final type =
              resolveBasicExpression<LTVal>(errors, _modScope, ioEntry.type);
          if (type == null) {
            // This prevents additional errors
            _modScope[ioEntry.name] = null;
          } else {
            final name = Naming.chooseName(ioEntry.name, null);
            if (ioEntry.isInput) {
              // ignore: invalid_use_of_protected_member
              if (rohdMod.tryInput(name) != null) {
                errors.add(DuplicateInput(ioEntry));
              } else {
                final (extern: extern, intern: intern) =
                    type.instantiateInput(rohdMod, name);
                // TODO: how to handle name conflicts?
                _modScope[ioEntry.name] = intern;
                io[ioEntry.name] = extern;
              }
            } else {
              if (rohdMod.tryOutput(name) != null) {
                errors.add(DuplicateOutput(ioEntry));
              } else {
                final (extern: extern, intern: intern) =
                    type.instantiateOutput(rohdMod, name);
                // TODO: how to handle name conflicts?
                _modScope[ioEntry.name] = intern;
                io[ioEntry.name] = extern;
              }
            }
          }
        case InterfaceIO():
          final interfaceInstantiationFn =
              resolveBasicExpression<InterfaceReferenceVal>(
                  errors, _modScope, ioEntry.type);
          if (interfaceInstantiationFn != null) {
            final interfaceInstance = interfaceInstantiationFn.instantiate(
                rohdMod, ioEntry.isConsumer);
            _modScope[ioEntry.name] = interfaceInstance;
            interfaces[ioEntry.name] = interfaceInstance;
          }
      }
    }

    for (final statement in parsedModule.statements) {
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

    allErrors.addAll(errors);
  }

  Future<void> build() async {
    if (errors.isNotEmpty) {
      throw "Cannot build when module has errors";
    }
    return rohdMod.build();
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
          _modScope[statement.name] = null;
        } else {
          if (_modScope.containsKey(statement.name)) {
            errors.add(DuplicateLogic(statement));
          } else {
            final newWire = type.instantiate(statement.name);
            if (statement.value != null) {
              final value = resolveLogicExpression(
                  errors, _modScope, statement.value!, type);
              if (value != null) {
                attemptAssign(newWire, value, statement);
              }
            }
            _modScope[statement.name] = newWire;
          }
        }

      case LogicStatement():
        switch (statement.type) {
          case LogicType.assign:
            // TODO: We could support block assignments
            if (statement.exp is! AssignmentExpression) {
              errors.add(NonAssignmentExpression(statement.exp));
            } else {
              final exp = statement.exp as AssignmentExpression;
              final target = resolveBasicExpression<LogicVal>(
                  errors, _modScope, exp.target);
              if (target != null) {
                final value = resolveLogicExpression(
                    errors, _modScope, exp.value, target.logicType);
                if (value != null) {
                  attemptAssign(target, value, statement);
                }
              }
            }
          case LogicType.comb || LogicType.seq:
            final assignments = computeConditionalAssignments(
                errors, _modScope, statement.exp, null);
            if (statement.type == LogicType.comb) {
              Combinational([assignments]);
            } else {
              assert(statement.type == LogicType.seq); // Unreachable
              final LogicVal? clock;
              if (statement.clock != null) {
                clock = resolveLogicExpression(
                    errors, _modScope, statement.clock!, LogicClockType());
              } else {
                clock = defaultClock;
              }
              if (clock != null) {
                Sequential(clock.logic, [assignments]);
              }
            }
        }

      case ModuleInstantiationStatement():
        // TODO: module instantiation statement could be generalized to be same as interface or any meta var declaration
        final moduleInstance = resolveBasicExpression<ModuleInstanceVal>(
            errors, _modScope, statement.instantiation);

        if (moduleInstance != null) {
          moduleInstance.io["__defaultClock"]!.assignFrom(defaultClock);
          _modScope[statement.name] = moduleInstance;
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
      case LetStatement():
        _modScope[statement.ident.value] =
            resolveBasicExpression(errors, _modScope, statement.value);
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

Conditional computeConditionalAssignments(List<NeoError> errors,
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
      return computeConditionalAssignments(
          errors, logicScope, exp.value, target);
    case BlockExpression():
      final assignments = <Conditional>[];
      final newScope = Map.of(logicScope);
      for (var statement in exp.statements) {
        switch (statement) {
          case ExpressionStatement():
            assignments.add(computeConditionalAssignments(
                errors, newScope, statement.expression, null));
          case LogicStatement():
            errors.add(NestedLogicBlock(statement));
          case ModuleInstantiationStatement():
            throw "Module instantiation not yet supported in a block";
          case LogicDeclarationStatement():
            final type =
                resolveBasicExpression<LTVal>(errors, newScope, statement.type);
            if (type != null) {
              final newWire = type.instantiate(statement.name);
              if (statement.value != null) {
                assignments.add(computeConditionalAssignments(
                    errors, newScope, statement.value!, newWire));
              }
              newScope[statement.name] = newWire;
            }
          case LetStatement():
            newScope[statement.ident.value] =
                resolveBasicExpression(errors, newScope, statement.value);
        }
      }
      if (exp.returnExpression != null) {
        assignments.add(computeConditionalAssignments(
            errors, newScope, exp.returnExpression!, ret));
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
            computeConditionalAssignments(
                errors, logicScope, exp.trueBranch, ret)
          ],
          orElse: exp.falseBranch != null
              ? [
                  computeConditionalAssignments(
                      errors, logicScope, exp.falseBranch!, ret)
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
              computeConditionalAssignments(errors, logicScope, val, ret)
            ];
          }
          return null;
        }

        final condition = resolveLogicExpression(
            errors, logicScope, cond, switchExp.logicType);
        if (condition == null) {
          return null;
        }
        final value =
            computeConditionalAssignments(errors, logicScope, val, ret);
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

      CaseItem? caseMap(
          (IdentifierExpression, IdentifierExpression?, Expression) c) {
        final (cond, dataName, val) = c;
        final variantName = cond.value;

        if (variantName == "_") {
          if (defaultCase != null) {
            errors.add(MultipleDefaultCases(cond));
          } else {
            defaultCase = [
              computeConditionalAssignments(errors, logicScope, val, ret)
            ];
          }
          return null;
        }

        final condition = switchExp.logicType.variants[variantName]!;

        VariableScope newScope = logicScope;
        if (dataName != null) {
          final data = switchExp.getDataVariant(variantName);
          if (data == null) {
            errors.add(UnionVariantNoData(dataName, variantName));
          } else {
            newScope = Map.of(logicScope)..[dataName.value] = data;
          }
        }

        final value = computeConditionalAssignments(errors, newScope, val, ret);
        return CaseItem(
            Const(condition.$1, width: switchExp.logicType.tagWidth), [value]);
      }
      final cases = exp.cases.map(caseMap).nonNulls.toList();

      return Case(switchExp.tagLogic, cases, defaultItem: defaultCase);
    case LogicFunctionCallExpression():
      final fn =
          resolveBasicExpression<LogicFunctionVal>(errors, logicScope, exp.fn)!;
      final args = exp.args
          .map((e) => resolveBasicExpression<LogicVal>(errors, logicScope, e)!)
          .toList();
      return fn.call(errors, args, ret);
    case _:
      if (ret == null) {
        errors.add(UnexpectedReturn(exp));
        return ConditionalGroup([]);
      } else {
        // Simple expressions can just be resolved to a logic value
        final val =
            resolveLogicExpression(errors, logicScope, exp, ret.logicType);
        if (val == null) {
          return ConditionalGroup([]);
        }
        final cAssign = ret.conditionalAssignFrom(val);
        if (cAssign == null) {
          // TODO: it's not really that the assignment is incompatible since
          // we already type checked, but that the target is not assignable
          errors
              .add(IncompatibleAssignment(exp, val.typeString, ret.typeString));
          return ConditionalGroup([]);
        } else {
          return cAssign;
        }
      }
  }
}

// TODO: support parameterizable delay
/// An ROHD module that delays a wire by one cycle
class Register extends Module with SystemVerilog {
  late final String _clockName;
  late final String _inName;
  late final String _outName;

  late final Logic _clock = input(_clockName);
  late final Logic _in = input(_inName);
  late final Logic out = output(_outName);

  final int width;

  Register(Logic clock, Logic in_, {super.name = 'register'})
      : width = in_.width {
    _clockName = Naming.unpreferredName('_clock_${clock.name}');
    _inName = Naming.unpreferredName('_in_${in_.name}');
    _outName = Naming.unpreferredName('_${name}_out_${in_.name}');

    addInput(_clockName, clock, width: 1);
    addInput(_inName, in_, width: width);
    addOutput(_outName, width: width);

    _setup();
  }

  void _setup() {
    // TODO: should we run on init?
    _execute(); // for initial values
    _clock.posedge.listen((args) {
      _execute();
    });
  }

  /// Executes the functional behavior of this gate.
  void _execute() {
    out.put(_in.value);
  }

  @override
  String instantiationVerilog(
      String instanceType, String instanceName, Map<String, String> ports) {
    assert(inputs.length == 2, 'Gate has exactly two inputs');
    assert(outputs.length == 1, 'Gate has exactly two outputs');

    final clock = ports[_clockName]!;
    final in_ = ports[_inName]!;
    // TODO: figure out why this string gets prepended with "_in1"
    final out = ports[_outName]!;

    return 'always @(posedge $clock) $out <= $in_;';
  }
}
