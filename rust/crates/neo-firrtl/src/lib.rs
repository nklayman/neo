pub mod emit;
pub mod split;

pub use emit::{FirrtlError, FirrtlOptions, emit_firrtl};

#[cfg(test)]
mod tests;
