//! Built-in operations shared by name resolution, checking, lowering and IDE help.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    PopCount,
    FirstOne,
    PriorityEncode,
    OneHot,
    SelectBit,
    SelectSlice,
    Truncate,
    WideAdd,
    FullMul,
    SDiv,
    SRem,
    SelectOneHot,
    Zip,
    Reduce,
    Fold,
    MapIndexed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    Bits,
    Int,
    Array,
}

impl Operation {
    pub const ALL: &'static [Self] = &[
        Self::PopCount,
        Self::FirstOne,
        Self::PriorityEncode,
        Self::OneHot,
        Self::SelectBit,
        Self::SelectSlice,
        Self::Truncate,
        Self::WideAdd,
        Self::FullMul,
        Self::SDiv,
        Self::SRem,
        Self::SelectOneHot,
        Self::Zip,
        Self::Reduce,
        Self::Fold,
        Self::MapIndexed,
    ];
    pub fn signature(self) -> (&'static str, &'static [&'static str], &'static str) {
        match self {
            Self::PopCount => ("popCount", &[], "popCount() -> Int(clog2(w+1))"),
            Self::FirstOne => ("firstOne", &[], "firstOne() -> Bits(w)"),
            Self::PriorityEncode => (
                "priorityEncode",
                &[],
                "priorityEncode() -> Option(Bits(clog2(w)))",
            ),
            Self::OneHot => ("oneHot", &["n"], "oneHot(n) -> Bits(n)"),
            Self::SelectBit => ("selectBit", &["idx"], "selectBit(idx) -> Bits(1)"),
            Self::SelectSlice => (
                "selectSlice",
                &["idx", "width"],
                "selectSlice(idx, width) -> Bits(width)",
            ),
            Self::Truncate => ("truncate", &["width"], "truncate(width) -> vector"),
            Self::WideAdd => ("wideAdd", &["rhs"], "wideAdd(rhs) -> Int(w+1)"),
            Self::FullMul => ("fullMul", &["rhs"], "fullMul(rhs) -> Int(2*w)"),
            Self::SDiv => ("sdiv", &["rhs"], "sdiv(rhs) -> Int(w)"),
            Self::SRem => ("srem", &["rhs"], "srem(rhs) -> Int(w)"),
            Self::SelectOneHot => ("selectOneHot", &["mask"], "selectOneHot(mask) -> elem"),
            Self::Zip => ("zip", &["other"], "zip(other) -> Array"),
            Self::Reduce => ("reduce", &["fn"], "reduce(fn) -> elem"),
            Self::Fold => ("fold", &["init", "fn"], "fold(init, fn) -> acc"),
            Self::MapIndexed => ("mapIndexed", &["fn"], "mapIndexed(fn) -> Array"),
        }
    }
    pub fn supports(self, receiver: Receiver) -> bool {
        use Operation::*;
        match self {
            Zip | MapIndexed | Fold | Reduce | SelectOneHot => receiver == Receiver::Array,
            SDiv | SRem | WideAdd | FullMul => receiver == Receiver::Int,
            _ => receiver != Receiver::Array,
        }
    }
    pub fn lookup(name: &str, receiver: Receiver) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|op| op.signature().0 == name && op.supports(receiver))
    }
}
