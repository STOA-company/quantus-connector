use rust_decimal::Decimal;

/// A currency identifier from the caller's contract, without a supported-currency list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Currency(String);

impl Currency {
    pub fn new(code: impl Into<String>) -> Result<Self, MoneyError> {
        let code = code.into();
        if code.is_empty() || code.trim() != code {
            return Err(MoneyError::InvalidCurrency);
        }
        Ok(Self(code))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoneyError {
    InvalidCurrency,
    InvalidDecimal,
    CurrencyMismatch,
    Overflow,
    Inexact,
}

impl std::fmt::Display for MoneyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidCurrency => "invalid currency",
            Self::InvalidDecimal => "invalid decimal",
            Self::CurrencyMismatch => "currency mismatch",
            Self::Overflow => "decimal overflow",
            Self::Inexact => "decimal result cannot be represented exactly",
        })
    }
}
impl std::error::Error for MoneyError {}

/// Amount and currency are inseparable.
///
/// ```compile_fail
/// use qb_types::{Money, Qty};
/// fn invalid(m: Money, q: Qty) { let _ = m + q; }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Money {
    amount: Decimal,
    currency: Currency,
}
impl Money {
    pub fn parse(amount: &str, currency: Currency) -> Result<Self, MoneyError> {
        let amount = Decimal::from_str_exact(amount).map_err(|_| MoneyError::InvalidDecimal)?;
        Ok(Self { amount, currency })
    }
    pub fn amount(&self) -> String {
        self.amount.to_string()
    }
    pub fn currency(&self) -> &Currency {
        &self.currency
    }
    pub fn is_negative(&self) -> bool {
        self.amount.is_sign_negative() && !self.amount.is_zero()
    }
    pub fn is_zero(&self) -> bool {
        self.amount.is_zero()
    }
    pub fn checked_add(&self, other: &Self) -> Result<Self, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch);
        }
        self.exact_arithmetic(other, false)
    }
    pub fn checked_sub(&self, other: &Self) -> Result<Self, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch);
        }
        self.exact_arithmetic(other, true)
    }

    fn exact_arithmetic(&self, other: &Self, subtract: bool) -> Result<Self, MoneyError> {
        let left = self.amount.normalize();
        let right = other.amount.normalize();
        let scale = left.scale().max(right.scale());
        let align = |value: Decimal| {
            10_i128
                .checked_pow(scale - value.scale())?
                .checked_mul(value.mantissa())
        };
        let result = align(left).and_then(|a| {
            let b = align(right)?;
            if subtract {
                a.checked_sub(b)
            } else {
                a.checked_add(b)
            }
        });
        let mut mantissa = result.ok_or(MoneyError::Inexact)?;
        let mut result_scale = scale;
        let max = Decimal::MAX.mantissa();
        while mantissa.unsigned_abs() > max.unsigned_abs() && result_scale > 0 && mantissa % 10 == 0
        {
            mantissa /= 10;
            result_scale -= 1;
        }
        let exact = Decimal::try_from_i128_with_scale(mantissa, result_scale).map_err(|_| {
            if result_scale == 0 {
                MoneyError::Overflow
            } else {
                MoneyError::Inexact
            }
        })?;
        // Retain Decimal's ordinary scale and display whenever its result is exact.
        let ordinary = if subtract {
            self.amount.checked_sub(other.amount)
        } else {
            self.amount.checked_add(other.amount)
        };
        let amount = ordinary.filter(|value| *value == exact).unwrap_or(exact);
        Ok(Self {
            amount,
            currency: self.currency.clone(),
        })
    }
}

macro_rules! decimal_value {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name(Decimal);
        impl $name {
            pub fn parse(value: &str) -> Result<Self, MoneyError> {
                Decimal::from_str_exact(value)
                    .map(Self)
                    .map_err(|_| MoneyError::InvalidDecimal)
            }
            pub fn value(&self) -> String {
                self.0.to_string()
            }
        }
    };
}
decimal_value!(Qty);
/// A price cannot be multiplied by a floating point value.
/// ```compile_fail
/// use qb_types::Price;
/// fn invalid(p: Price) { let _ = p * 1.1_f64; }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Price {
    amount: Decimal,
    currency: Currency,
}
impl Price {
    pub fn parse(value: &str, currency: Currency) -> Result<Self, MoneyError> {
        Ok(Self {
            amount: Decimal::from_str_exact(value).map_err(|_| MoneyError::InvalidDecimal)?,
            currency,
        })
    }
    pub fn amount(&self) -> String {
        self.amount.to_string()
    }
    pub fn currency(&self) -> &Currency {
        &self.currency
    }
}
