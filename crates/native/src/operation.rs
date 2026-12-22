//! Instructions that are done in Rust, because processors differ in them or because they are rare

use wasmparser::{Operator, ValType};

macro_rules! operations {
    ($($name:ident $(= $op:ident $n:literal $ty:ident)?,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq)]
        #[repr(u32)]
        pub enum Operation { $($name,)* }

        impl Operation {
            const ALL: &'static [Operation] = &[$(Operation::$name,)*];

            /// The operation for an instruction, how many operands it has, and the type of the result
            pub fn of(op: &Operator) -> Option<(Operation, usize, ValType)> {
                match op {
                    $($(Operator::$op { .. } => Some((Operation::$name, $n, ValType::$ty)),)?)*
                    _ => None,
                }
            }
        }
    };
}

operations! {
    Grow, Copy, Fill,
    Divide, DivideUnsigned, Rest, RestUnsigned,
    Ones32 = I32Popcnt 1 I32,
    Ones64 = I64Popcnt 1 I64,
    Ceil32 = F32Ceil 1 F32,
    Floor32 = F32Floor 1 F32,
    Trunc32 = F32Trunc 1 F32,
    Nearest32 = F32Nearest 1 F32,
    Sign32 = F32Copysign 2 F32,
    Ceil64 = F64Ceil 1 F64,
    Floor64 = F64Floor 1 F64,
    Trunc64 = F64Trunc 1 F64,
    Nearest64 = F64Nearest 1 F64,
    Sign64 = F64Copysign 2 F64,
    I32F32 = I32TruncF32S 1 I32,
    U32F32 = I32TruncF32U 1 I32,
    I32F64 = I32TruncF64S 1 I32,
    U32F64 = I32TruncF64U 1 I32,
    I64F32 = I64TruncF32S 1 I64,
    U64F32 = I64TruncF32U 1 I64,
    I64F64 = I64TruncF64S 1 I64,
    U64F64 = I64TruncF64U 1 I64,
    NearI32F32 = I32TruncSatF32S 1 I32,
    NearU32F32 = I32TruncSatF32U 1 I32,
    NearI32F64 = I32TruncSatF64S 1 I32,
    NearU32F64 = I32TruncSatF64U 1 I32,
    NearI64F32 = I64TruncSatF32S 1 I64,
    NearU64F32 = I64TruncSatF32U 1 I64,
    NearI64F64 = I64TruncSatF64S 1 I64,
    NearU64F64 = I64TruncSatF64U 1 I64,
    F32U64 = F32ConvertI64U 1 F32,
    F64U64 = F64ConvertI64U 1 F64,
}

pub const BY_ZERO: &str = "integer divide by zero";
pub const NO_NUMBER: &str = "invalid conversion to integer";
pub const TOO_LARGE: &str = "integer overflow";

/// Between the two limits, which don't belong to it, a number can be converted.
fn check(x: f64, above: f64, below: f64) -> Result<f64, &'static str> {
    if x.is_nan() {
        Err(NO_NUMBER)
    } else if x > above && x < below {
        Ok(x)
    } else {
        Err(TOO_LARGE)
    }
}

#[allow(clippy::eq_op)]
/// The result of rounding `x`. If that isn't a number, adding marks it as one that was calculated with.
fn quiet<F: Copy + PartialEq + core::ops::Add<Output = F>>(x: F, rounded: F) -> F {
    if x == x {
        rounded
    } else {
        x + x
    }
}

impl Operation {
    pub fn from_number(n: u32) -> Operation {
        Operation::ALL[n as usize]
    }

    /// Calculates the result, for all but those that need the memory.
    pub fn calculate(self, a: u64, b: u64) -> Result<u64, &'static str> {
        use Operation as O;
        const I32: (f64, f64) = (-2147483649.0, 2147483648.0);
        const U32: (f64, f64) = (-1.0, 4294967296.0);
        // The next number below -2^63 as a float is much further away.
        const I64: (f64, f64) = (-9223372036854777856.0, 9223372036854775808.0);
        const U64: (f64, f64) = (-1.0, 18446744073709551616.0);
        let (x, y) = (f32::from_bits(a as u32), f64::from_bits(a));
        let small = |x: f32| x.to_bits() as u64;
        let from32 = |(above, below)| check(x as f64, above, below);
        let from64 = |(above, below)| check(y, above, below);
        Ok(match self {
            O::Grow | O::Copy | O::Fill => unreachable!("these need the memory"),
            O::Divide => {
                if b == 0 {
                    return Err(BY_ZERO);
                }
                (a as i64).checked_div(b as i64).ok_or(TOO_LARGE)? as u64
            }
            O::DivideUnsigned => a.checked_div(b).ok_or(BY_ZERO)?,
            O::Rest if b == 0 => return Err(BY_ZERO),
            O::Rest => (a as i64).wrapping_rem(b as i64) as u64,
            O::RestUnsigned => a.checked_rem(b).ok_or(BY_ZERO)?,
            O::Ones32 => (a as u32).count_ones() as u64,
            O::Ones64 => a.count_ones() as u64,
            O::Ceil32 => small(quiet(x, libm::ceilf(x))),
            O::Floor32 => small(quiet(x, libm::floorf(x))),
            O::Trunc32 => small(quiet(x, libm::truncf(x))),
            O::Nearest32 => small(quiet(x, libm::rintf(x))),
            O::Sign32 => a & 0x7fff_ffff | b & 0x8000_0000,
            O::Ceil64 => quiet(y, libm::ceil(y)).to_bits(),
            O::Floor64 => quiet(y, libm::floor(y)).to_bits(),
            O::Trunc64 => quiet(y, libm::trunc(y)).to_bits(),
            O::Nearest64 => quiet(y, libm::rint(y)).to_bits(),
            O::Sign64 => a & !(1 << 63) | b & 1 << 63,
            O::I32F32 => from32(I32)? as i32 as u32 as u64,
            O::U32F32 => from32(U32)? as u32 as u64,
            O::I32F64 => from64(I32)? as i32 as u32 as u64,
            O::U32F64 => from64(U32)? as u32 as u64,
            O::I64F32 => from32(I64)? as i64 as u64,
            O::U64F32 => from32(U64)? as u64,
            O::I64F64 => from64(I64)? as i64 as u64,
            O::U64F64 => from64(U64)? as u64,
            O::NearI32F32 => x as i32 as u32 as u64,
            O::NearU32F32 => x as u32 as u64,
            O::NearI32F64 => y as i32 as u32 as u64,
            O::NearU32F64 => y as u32 as u64,
            O::NearI64F32 => x as i64 as u64,
            O::NearU64F32 => x as u64,
            O::NearI64F64 => y as i64 as u64,
            O::NearU64F64 => y as u64,
            O::F32U64 => small(a as f32),
            O::F64U64 => (a as f64).to_bits(),
        })
    }
}
