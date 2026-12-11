//! expect: clippy::float_arithmetic

pub fn double<T: Into<f32>>(x: T) -> bool {
    x.into() * 2.0_f32 > 1.0_f32
}
