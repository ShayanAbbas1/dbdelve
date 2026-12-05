//! Remote termination outcomes. Never owns the local tunnel or credentials.

/// What a `aws ssm terminate-session` attempt established about the remote
/// session. Only bounded, recognised CLI diagnostics pick an outcome other
/// than [`Outcome::Unconfirmed`]; raw output is never kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A successful JSON response named the session.
    Confirmed,
    /// Credentials are missing or expired: the user must refresh them.
    AuthenticationRequired,
    /// The identity may not terminate the session: the user must fix IAM.
    PermissionDenied,
    /// A throttle, timeout or service failure worth retrying automatically.
    Transient,
    /// The session ID never arrived, so nothing could be terminated.
    MissingId,
    /// Anything else: the session may still be open.
    Unconfirmed,
}

impl Outcome {
    /// Whether a retry without user action may succeed.
    pub fn is_transient(self) -> bool {
        self == Self::Transient
    }
    /// Whether the user has to refresh credentials or permissions first.
    pub fn needs_user_action(self) -> bool {
        matches!(self, Self::AuthenticationRequired | Self::PermissionDenied)
    }
}

pub(crate) fn classify(success: bool, stdout: &[u8], stderr: &[u8], session: &str) -> Outcome {
    if stdout.len() > 16 * 1024 || stderr.len() > 16 * 1024 {
        return Outcome::Unconfirmed;
    }
    if success {
        return if super::cleanup_response(stdout, session) {
            Outcome::Confirmed
        } else {
            Outcome::Unconfirmed
        };
    }
    let Ok(error) = std::str::from_utf8(stderr) else {
        return Outcome::Unconfirmed;
    };
    let error = error.trim();
    let error = error
        .strip_prefix("aws: [ERROR]:")
        .map_or(error, str::trim_start);
    if let Some(rest) = error.strip_prefix("An error occurred (")
        && let Some((code, suffix)) =
            rest.split_once(") when calling the TerminateSession operation")
    {
        let header_matches = suffix.starts_with(':')
            || suffix
                .strip_prefix(" (reached max retries: ")
                .and_then(|rest| rest.split_once("):"))
                .is_some_and(|(count, _)| {
                    !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
                });
        if !header_matches {
            return Outcome::Unconfirmed;
        }
        return match code {
            "ExpiredToken"
            | "ExpiredTokenException"
            | "InvalidClientTokenId"
            | "UnrecognizedClientException"
            | "InvalidIdentityToken" => Outcome::AuthenticationRequired,
            "AccessDenied" | "AccessDeniedException" | "UnauthorizedOperation" => {
                Outcome::PermissionDenied
            }
            "Throttling"
            | "ThrottlingException"
            | "TooManyRequestsException"
            | "RequestTimeout"
            | "RequestTimeoutException"
            | "InternalServerError"
            | "InternalServerErrorException"
            | "ServiceUnavailable"
            | "ServiceUnavailableException" => Outcome::Transient,
            _ => Outcome::Unconfirmed,
        };
    }
    if error.starts_with("Unable to locate credentials.")
        || error.starts_with("Error loading SSO Token:")
        || error.starts_with("Token has expired and refresh failed")
        || error.starts_with(
            "Error when retrieving token from sso: Token has expired and refresh failed",
        )
        || error.starts_with(
            "The SSO session associated with this profile has expired or is otherwise invalid",
        )
    {
        Outcome::AuthenticationRequired
    } else if error.starts_with("Could not connect to the endpoint URL:")
        || error.starts_with("Connect timeout on endpoint URL:")
        || error.starts_with("Read timeout on endpoint URL:")
        || error.starts_with(
            "Connection was closed before we received a valid response from endpoint URL:",
        )
    {
        Outcome::Transient
    } else {
        Outcome::Unconfirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_classifies_only_recognized_failures() {
        for (diagnostic, expected) in [
            (
                "An error occurred (ExpiredTokenException) when calling the TerminateSession operation: secret",
                Outcome::AuthenticationRequired,
            ),
            (
                "An error occurred (AccessDeniedException) when calling the TerminateSession operation: secret",
                Outcome::PermissionDenied,
            ),
            (
                "An error occurred (ThrottlingException) when calling the TerminateSession operation: secret",
                Outcome::Transient,
            ),
            (
                "Could not connect to the endpoint URL: https://example.test",
                Outcome::Transient,
            ),
            (
                "Error when retrieving credentials from custom-process: AccessDeniedException network timeout",
                Outcome::Unconfirmed,
            ),
            ("arbitrary authentication timeout", Outcome::Unconfirmed),
        ] {
            assert_eq!(classify(false, b"", diagnostic.as_bytes(), "s-1"), expected);
        }
    }
    #[test]
    fn cleanup_accepts_cli_prefix_and_numeric_retry_suffix_only() {
        for prefix in ["", "aws: [ERROR]: "] {
            for suffix in [
                "",
                " (reached max retries: 1)",
                " (reached max retries: 12)",
            ] {
                for (code, expected) in [
                    ("ExpiredTokenException", Outcome::AuthenticationRequired),
                    ("AccessDeniedException", Outcome::PermissionDenied),
                    ("InternalServerError", Outcome::Transient),
                    ("UnknownError", Outcome::Unconfirmed),
                ] {
                    let error = format!(
                        "{prefix}An error occurred ({code}) when calling the TerminateSession operation{suffix}: private details"
                    );
                    assert_eq!(
                        classify(false, b"", error.as_bytes(), "s-1"),
                        expected,
                        "{prefix}/{code}/{suffix}"
                    );
                }
            }
            let error = format!("{prefix}Could not connect to the endpoint URL: private endpoint");
            assert_eq!(
                classify(false, b"", error.as_bytes(), "s-1"),
                Outcome::Transient
            );
        }
        for header in [
            "StartSession operation:",
            "TerminateSession operation (reached max retries: ):",
            "TerminateSession operation (reached max retries: many):",
            "TerminateSession operation (reached max retries: -1):",
            "TerminateSession operation extra:",
        ] {
            let error = format!(
                "aws: [ERROR]: An error occurred (InternalServerError) when calling the {header} private details"
            );
            assert_eq!(
                classify(false, b"", error.as_bytes(), "s-1"),
                Outcome::Unconfirmed
            );
        }
    }
    #[test]
    fn cleanup_confirmation_requires_success_and_matching_bounded_json() {
        let good = br#"{"SessionId":"s-1"}"#;
        assert_eq!(classify(true, good, b"", "s-1"), Outcome::Confirmed);
        for (success, stdout) in [
            (false, good.as_slice()),
            (true, br#"{"SessionId":"s-2"}"#.as_slice()),
            (true, b"garbage".as_slice()),
        ] {
            assert_eq!(classify(success, stdout, b"", "s-1"), Outcome::Unconfirmed);
        }
        assert_eq!(
            classify(true, &vec![b' '; 16385], b"", "s-1"),
            Outcome::Unconfirmed
        );
    }
    #[test]
    fn only_transient_failures_retry_without_the_user() {
        for outcome in [
            Outcome::Confirmed,
            Outcome::AuthenticationRequired,
            Outcome::PermissionDenied,
            Outcome::Transient,
            Outcome::MissingId,
            Outcome::Unconfirmed,
        ] {
            assert_eq!(outcome.is_transient(), outcome == Outcome::Transient);
            assert_eq!(
                outcome.needs_user_action(),
                matches!(
                    outcome,
                    Outcome::AuthenticationRequired | Outcome::PermissionDenied
                )
            );
        }
    }
}
