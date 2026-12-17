use std::fmt;

#[cfg(feature = "dyno")]
mod emit;
#[cfg(feature = "dyno")]
mod ffi;

/// Configuration options for Dyno-IR code generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DynoOptions {}

/// Errors produced during Dyno-IR emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynoError {
    /// Dyno-IR support was not compiled into this build.
    FeatureDisabled,
    /// The design contains no modules to emit.
    NoModules,
    /// Structural or value error encountered during lowering.
    InvalidIr(String),
}

impl fmt::Display for DynoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DynoError::FeatureDisabled => write!(
                f,
                "Dyno-IR support is disabled in this build (enable the `dyno` Cargo feature)"
            ),
            DynoError::NoModules => write!(f, "design contains no modules for Dyno-IR emission"),
            DynoError::InvalidIr(msg) => write!(f, "invalid IR for Dyno-IR emission: {msg}"),
        }
    }
}

impl std::error::Error for DynoError {}

#[cfg(feature = "dyno")]
pub use emit::emit_dyno;

#[cfg(not(feature = "dyno"))]
pub fn emit_dyno(_design: &neo_ir::IrDesign, _opts: &DynoOptions) -> Result<String, DynoError> {
    Err(DynoError::FeatureDisabled)
}

#[cfg(all(test, feature = "dyno"))]
mod tests;

#[cfg(all(test, not(feature = "dyno")))]
mod disabled_tests {
    use super::*;

    #[test]
    fn emit_dyno_reports_feature_disabled() {
        let err = emit_dyno(&neo_ir::IrDesign::new(), &DynoOptions::default())
            .expect_err("emit_dyno should fail when `dyno` feature is disabled");
        assert_eq!(err, DynoError::FeatureDisabled);
        assert!(err.to_string().contains("dyno"));
    }
}
