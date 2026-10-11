/// Longest allowed service name.
pub const MAX_NAME_LEN: usize = 30;

/// Why a service name is invalid.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("name is empty")]
    Empty,
    #[error("name is longer than {MAX_NAME_LEN} characters")]
    TooLong,
    #[error("name may only contain lowercase letters, digits and hyphens")]
    InvalidChar,
    #[error("name must start and end with a letter or digit")]
    EdgeHyphen,
}

/// Checks `^[a-z0-9]([a-z0-9-]*[a-z0-9])?$`, 1–30 characters.
pub fn validate_name(name: &str) -> Result<(), NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.len() > MAX_NAME_LEN {
        return Err(NameError::TooLong);
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(NameError::InvalidChar);
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Err(NameError::EdgeHyphen);
    }
    Ok(())
}
