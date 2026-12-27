/// A user ID can only be introduced by the future database boundary.
///
/// ```compile_fail
/// use qb_types::{AccountId, UserId};
/// fn user(_: UserId) {}
/// fn wrong(id: AccountId) { user(id); }
/// ```
///
/// ```compile_fail
/// use qb_types::UserId;
/// let _ = UserId(1);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserId(u64);

macro_rules! id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub struct $name(String);
        impl $name {
            pub fn new(value: impl Into<String>) -> Option<Self> {
                let value = value.into();
                if value.is_empty() {
                    None
                } else {
                    Some(Self(value))
                }
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
    };
}
id!(AccountId);
id!(OrderIntentId);
id!(PaymentId);
id!(JobId);

/// An opaque server-issued fingerprint; issuance belongs to a later money path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);
