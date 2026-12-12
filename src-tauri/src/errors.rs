//! User-readable command errors. Details go to the log, never tokens.

use mcpwarp_core::auth::AuthError;
use mcpwarp_core::config::ConfigError;
use mcpwarp_core::engine::EngineError;
use mcpwarp_core::processes::SecretError;

pub fn auth(e: &AuthError) -> String {
    match e {
        AuthError::Discovery(_) | AuthError::Http(_) => {
            "Couldn't reach the mcpwarp sign-in service. Check your internet connection and try again."
        }
        AuthError::Expired => "The sign-in code expired. Start again to get a new one.",
        AuthError::AccessDenied => "Sign-in was declined in the browser.",
        AuthError::InvalidGrant => "That sign-in is no longer valid. Please start again.",
        AuthError::OAuth { .. } | AuthError::Protocol(_) => {
            "The sign-in service sent an unexpected answer. Try again in a moment."
        }
        AuthError::InvalidPat => {
            "That doesn't look like an mcpwarp access token. It should start with mcpwarp_pat_."
        }
        AuthError::Store(_) => "Couldn't use the system keychain to store your sign-in.",
    }
    .to_owned()
}

pub fn engine(e: EngineError) -> String {
    match e {
        EngineError::Duplicate(n) => format!("You already have a server called “{n}”."),
        EngineError::NotFound(n) => format!("There is no server called “{n}” any more."),
        EngineError::InvalidConfig(ConfigError::InvalidName(e)) => {
            format!("That name won't work: {e}.")
        }
        EngineError::InvalidConfig(e) => sentence(&e.to_string()),
        EngineError::Gone => "mcpwarp is restarting. Try again in a moment.".to_owned(),
    }
}

pub fn secrets(e: &SecretError) -> String {
    match e {
        SecretError::TooLarge(_) => {
            "These settings are too long to keep in the system keychain. Shorten them and try again."
        }
        SecretError::Store(_) => "Couldn't use the system keychain for this server's settings.",
    }
    .to_owned()
}

/// `what` is what was being saved: "servers" or "settings".
pub fn config(what: &str, e: &ConfigError) -> String {
    format!("Couldn't save your {what}: {e}.")
}

fn sentence(s: &str) -> String {
    let mut c = s.chars();
    let mut out: String = match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    };
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_errors_read_as_sentences() {
        assert_eq!(
            engine(EngineError::Duplicate("echo".into())),
            "You already have a server called “echo”."
        );
        assert_eq!(
            engine(EngineError::InvalidConfig(ConfigError::EmptyCommand)),
            "The command is empty."
        );
        assert_eq!(
            engine(EngineError::InvalidConfig(ConfigError::NeedsNewerVersion)),
            "This server needs a newer version of mcpwarp."
        );
        assert!(!secrets(&SecretError::Store("detail".into())).contains("detail"));
        assert!(
            engine(EngineError::InvalidConfig(ConfigError::InvalidName(
                mcpwarp_core::config::NameError::EdgeHyphen
            )))
            .starts_with("That name won't work")
        );
    }

    #[test]
    fn auth_errors_carry_no_detail() {
        let e = AuthError::OAuth {
            error: "invalid_client".into(),
            description: Some("secret-ish detail".into()),
        };
        assert!(!auth(&e).contains("secret-ish"));
    }
}
