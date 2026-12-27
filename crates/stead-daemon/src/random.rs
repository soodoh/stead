//! Fresh ids and nonces, from the operating system's CSPRNG.

use std::io;

use stead_protocol::{Nonce, Timestamp, Ulid};
use uuid::Uuid;

/// A fresh ULID: `now` in milliseconds, then 80 random bits.
pub fn ulid(now: Timestamp) -> io::Result<Ulid> {
    let mut random = [0; 16];
    getrandom::fill(&mut random[6..])?;
    let millis = u128::try_from(now.unix_millis()).unwrap_or(0) & ((1 << 48) - 1);
    Ok(Ulid::from_u128(millis << 80 | u128::from_be_bytes(random)))
}

/// A fresh UUIDv4, for a Harness session's id.
pub fn uuid() -> io::Result<Uuid> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

/// `N` fresh hexadecimal digits.
pub fn hex<const N: usize>() -> io::Result<String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes
        .iter()
        .map(|byte| format!("{:x}", byte & 0xf))
        .collect())
}

/// A fresh nonce for one connection's `server_hello`.
pub fn nonce() -> io::Result<Nonce> {
    let mut bytes = [0; Nonce::LEN];
    getrandom::fill(&mut bytes)?;
    Ok(Nonce::from_bytes(bytes))
}
