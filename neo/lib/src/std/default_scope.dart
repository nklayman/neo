import 'values.dart';
import 'meta_types.dart';

VariableScope makeDefaultScope() {
  var optionFn = MemoizedFnVal(
      [("data", LTType())],
      LTType(),
      (_, args) => LogicUnionType(
          "Option",
          {"Valid": (1, args[0] as LTVal), "Invalid": (0, null)},
          [("data", args[0])]));
  final VariableScope base = {
    // TODO: should these functions be memoized? Then type comparison would be
    // object identity instead of checking widths
    "Bits": NativeFnVal([("width", NatType())], LTType(),
        (_, args) => LogicBitsType((args[0] as NatVal).value)),
    "Int": NativeFnVal([("width", NatType())], LTType(),
        (_, args) => LogicIntType((args[0] as NatVal).value)),
    "Clock": LogicClockType(),
    "Array": NativeFnVal(
        [("element_type", LTType()), ("length", NatType())],
        LTType(),
        (_, args) => LogicArrayType(
              (args[0] as LTVal),
              (args[1] as NatVal).value,
            )),
    "Decoupled": MemoizedFnVal(
        [("data", LTType())],
        InterfaceReferenceType(),
        (errors, args) => InterfaceReferenceVal(
            {
              "ready": (isOut: false, type: LogicBitsType(1)),
              "req": (
                isOut: true,
                type: optionFn.call(errors, [args[0]]) as LTVal
              ),
            },
            "Decoupled",
            [("data", args[0])])),
    "Option": optionFn,
    "Tuple": NativeFnVal([], LTType(), restType: LTType(), (_, args) {
      return LogicTupleType(args.cast());
    }),
    "clog2": NativeFnVal([("value", NatType())], NatType(),
        (_, args) => NatVal(((args[0] as NatVal).value - 1).bitLength)),
    "Timing": NativeFnVal([], LogicTimingType(), (_, args) => LogicTimingVal()),
  };
  return base;
}
