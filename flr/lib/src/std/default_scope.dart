import 'values.dart';
import 'meta_types.dart';

VariableScope makeDefaultScope() {
  return {
    "Bits": NativeFnVal([("width", NatType())], LTType(),
        (args) => LogicBitsType((args[0] as NatVal).value)),
    "Int": NativeFnVal([("width", NatType())], LTType(),
        (args) => LogicIntType((args[0] as NatVal).value)),
    "Clock": LogicClockType(),
    "Array": NativeFnVal(
        [("element_type", LTType()), ("length", NatType())],
        LTType(),
        (args) => LogicArrayType(
              (args[0] as LTVal),
              (args[1] as NatVal).value,
            )),
  };
}
