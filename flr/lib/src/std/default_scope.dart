import 'package:flr/flr.dart';

import 'values.dart';
import 'meta_types.dart';

VariableScope makeDefaultScope() {
  return {
    "Bits": _BitsFn(),
    "Int": _IntFn(),
    "Clock": LogicClockType(),
  };
}

class _BitsFn extends FnVal {
  _BitsFn() : super([("width", NatType())], LTType());

  @override
  MetaVal callUnchecked(List<FlrError> errors, List<Val> args) {
    return LogicBitsType((args[0] as NatVal).value);
  }
}

class _IntFn extends FnVal {
  _IntFn() : super([("width", NatType())], LTType());

  @override
  MetaVal callUnchecked(List<FlrError> errors, List<Val> args) {
    return LogicIntType((args[0] as NatVal).value);
  }
}
