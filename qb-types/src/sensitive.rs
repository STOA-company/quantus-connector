use std::fmt;

pub struct Secret<T>(T);
pub struct Masked<T>(T);
macro_rules! sensitive {
    ($name:ident) => {
        impl<T> $name<T> {
            pub fn new(value: T) -> Self {
                Self(value)
            }
            pub fn expose(&self) -> &T {
                &self.0
            }
        }
        impl<T> fmt::Debug for $name<T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[REDACTED]")
            }
        }
        impl<T> fmt::Display for $name<T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("[REDACTED]")
            }
        }
    };
}
sensitive!(Secret);
sensitive!(Masked);
