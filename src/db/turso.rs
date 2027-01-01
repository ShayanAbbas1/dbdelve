#[cfg(feature = "native-turso")]
mod native;
#[cfg(not(feature = "native-turso"))]
pub(super) use super::remote::Turso as Connection;
#[cfg(feature = "native-turso")]
pub(super) use native::Connection;
#[cfg(feature = "native-turso")]
pub(super) use native::foreign_keys;

pub const INTERRUPTED: &str = "interrupted";
