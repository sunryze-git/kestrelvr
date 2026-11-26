/// Vulkan Video std structures, which have no `Default` in ash.
pub(crate) trait Zeroed {
    fn zeroed() -> Self;
}

macro_rules! impl_zeroed {
    ($($ty:ty),* $(,)?) => {
        $(impl $crate::zeroed::Zeroed for $ty {
            fn zeroed() -> Self {
                // SAFETY: a C struct of integers, bitfields, arrays and raw pointers, for which
                // all-zero bytes are a valid value.
                unsafe { std::mem::zeroed() }
            }
        })*
    };
}

pub(crate) use impl_zeroed;
