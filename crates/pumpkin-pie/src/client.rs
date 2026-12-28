//! Consumer and expansion side of the PumpkinPIE protocol.
//!
//! Consuming placeholders:
//!
//! ```no_run
//! use pumpkin_pie::{PieClient, PieError};
//!
//! # async fn render() -> Result<(), PieError> {
//! let pie = PieClient::new();
//! let line = pie.set_placeholders(Some("Steve"), "%player_ping%ms").await?;
//! # let _ = line.text;
//! # Ok(())
//! # }
//! ```
//!
//! Providing them:
//!
//! ```no_run
//! use pumpkin_pie::{Cache, IpcMessage, PieClient, PieError, answer};
//!
//! # async fn on_load() -> Result<(), PieError> {
//! PieClient::new().register_expansion("ranks", &["prefix"], Cache::Ttl { ms: 5_000 }).await?;
//! # Ok(())
//! # }
//!
//! # fn handle(message: IpcMessage) -> Result<IpcMessage, String> {
//! answer(&message, |ctx| Some("Admin".to_string())).map_err(|e| e.to_string())
//! # }
//! ```

use crate::protocol::{
    Cache, Line, MAX_ID_LENGTH, MAX_TEXT_LENGTH, ProtocolError, RegisteredPlaceholder, Request,
    ResolvedLine, Response, Success, decode_request, decode_response, encode,
};

/// Why a call to the provider did not produce a value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PieError {
    /// The provider is not loaded, the name is wrong, or the plugin messaged
    /// itself. The host reports all three the same way.
    #[error("{provider} is not reachable: it is not loaded, or the name is wrong")]
    Unreachable { provider: String },
    /// The provider answered, and refused.
    #[error("{provider} refused the request: {message}")]
    Refused { provider: String, message: String },
    /// The provider answered with something this client cannot read.
    #[error("{provider} sent a reply this client cannot read: {message}")]
    Malformed { provider: String, message: String },
    /// The provider answered, but not with the operation that was asked for.
    #[error("{provider} answered {operation} with the wrong response")]
    Mismatched {
        provider: String,
        operation: &'static str,
    },
    /// The request could not be encoded, so it was never sent.
    #[error("request could not be encoded: {0}")]
    Unencodable(#[source] ProtocolError),
}

/// What a caller needs to answer an `on_request` message.
#[derive(Debug, Clone, Copy)]
pub struct RequestContext<'a> {
    /// The namespace the provider asked about.
    pub namespace: &'a str,
    /// The full placeholder id, `namespace_name`.
    pub id: &'a str,
    /// The part after the namespace.
    pub name: &'a str,
    /// Name of the player the text is being rendered for, if any.
    pub viewer: Option<&'a str>,
    /// The token's argument, if it carried one.
    pub argument: Option<&'a str>,
}

/// What `register_expansion` actually applied, after the provider clamped the
/// TTL it was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    /// The names the provider now advertises for the namespace, lowercased.
    pub placeholders: Vec<String>,
    /// The cache the provider is actually applying, which may be shorter than
    /// the one requested. Read this rather than assuming you got what you asked
    /// for: asking for an hour comes back as `Ttl { ms: 60_000 }`.
    pub cache: Cache,
}

/// Talks to one PumpkinPIE provider over Pumpkin's inter-plugin IPC.
///
/// Holds no state, so it is cheap to keep one around for the life of a plugin.
#[derive(Debug, Clone)]
pub struct PieClient {
    provider: String,
}

impl Default for PieClient {
    fn default() -> Self {
        Self::new()
    }
}

impl PieClient {
    /// A client for the provider with the default name.
    #[must_use]
    pub fn new() -> Self {
        Self::with_provider(crate::protocol::PROVIDER)
    }

    /// A client for a provider registered under a different name.
    #[must_use]
    pub fn with_provider(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
        }
    }

    /// The plugin name this client sends to.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    async fn send(&self, request: &Request) -> Result<Success, PieError> {
        let bytes = encode(request).map_err(PieError::Unencodable)?;
        let reply =
            match pumpkin_plugin_api::ipc::send_ipc_message(self.provider.clone(), bytes).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(message)) => {
                    return Err(PieError::Refused {
                        provider: self.provider.clone(),
                        message,
                    });
                }
                Err(()) => {
                    return Err(PieError::Unreachable {
                        provider: self.provider.clone(),
                    });
                }
            };
        let response: Response = decode_response(&reply).map_err(|error| PieError::Malformed {
            provider: self.provider.clone(),
            message: error.to_string(),
        })?;
        response
            .into_success()
            .map_err(|message| PieError::Refused {
                provider: self.provider.clone(),
                message,
            })
    }

    /// Resolves every placeholder in `text`.
    ///
    /// `viewer` is a player **name**, or [`None`] to render without a player.
    /// The provider looks players up by name only, so a uuid resolves nothing.
    /// A player placeholder resolved without a viewer is left in the text as
    /// written and listed in [`ResolvedLine::unresolved`], exactly like an
    /// unknown placeholder.
    ///
    /// # Errors
    /// Returns [`PieError`] if the provider cannot be reached or refuses.
    pub async fn set_placeholders(
        &self,
        viewer: Option<&str>,
        text: &str,
    ) -> Result<ResolvedLine, PieError> {
        let success = self
            .send(&Request::SetPlaceholders {
                text: check_length(text, MAX_TEXT_LENGTH)?,
                viewer: viewer
                    .map(|name| check_length(name, MAX_ID_LENGTH))
                    .transpose()?,
                argument: None,
            })
            .await?;
        match success {
            Success::Resolved(line) => Ok(line),
            _ => Err(PieError::Mismatched {
                provider: self.provider.clone(),
                operation: "set_placeholders",
            }),
        }
    }

    /// Resolves many lines in one message.
    ///
    /// This is what a tab list or scoreboard refreshing every player should
    /// call: one message per refresh instead of one per player.
    ///
    /// **The whole request is refused when any line is too long.** This also
    /// protects callers using older providers that silently dropped such lines.
    ///
    /// # Errors
    /// Returns [`PieError::Unencodable`] if any line or viewer exceeds its length
    /// limit, and [`PieError`] if the provider cannot be reached or refuses.
    pub async fn set_placeholders_batch(
        &self,
        lines: &[(&str, &str)],
    ) -> Result<Vec<ResolvedLine>, PieError> {
        let requests = check_lines(lines)?;
        let success = self
            .send(&Request::SetPlaceholdersBatch { requests })
            .await?;
        match success {
            Success::ResolvedBatch { results } => Ok(results),
            _ => Err(PieError::Mismatched {
                provider: self.provider.clone(),
                operation: "set_placeholders_batch",
            }),
        }
    }

    /// One placeholder's value, or [`None`] when it is not registered.
    ///
    /// # Errors
    /// Returns [`PieError`] if the provider cannot be reached or refuses.
    pub async fn get_placeholder_value(
        &self,
        viewer: Option<&str>,
        id: &str,
    ) -> Result<Option<String>, PieError> {
        let success = self
            .send(&Request::GetPlaceholderValue {
                id: check_length(id, MAX_ID_LENGTH)?,
                viewer: viewer
                    .map(|name| check_length(name, MAX_ID_LENGTH))
                    .transpose()?,
                argument: None,
            })
            .await?;
        match success {
            Success::Value { value, .. } => Ok(value),
            _ => Err(PieError::Mismatched {
                provider: self.provider.clone(),
                operation: "get_placeholder_value",
            }),
        }
    }

    /// Every placeholder the provider knows, built in and contributed.
    ///
    /// # Errors
    /// Returns [`PieError`] if the provider cannot be reached or refuses.
    pub async fn get_registered_placeholders(
        &self,
    ) -> Result<Vec<RegisteredPlaceholder>, PieError> {
        let success = self.send(&Request::GetRegisteredPlaceholders).await?;
        match success {
            Success::Registered { placeholders } => Ok(placeholders),
            _ => Err(PieError::Mismatched {
                provider: self.provider.clone(),
                operation: "get_registered_placeholders",
            }),
        }
    }

    /// Claims `namespace` for this plugin, answering for `names`.
    ///
    /// Registering again replaces the name list and the cache setting. A
    /// namespace with no names means the expansion answers whatever it is asked
    /// for. `cache` says whether the provider may reuse its values, mirroring
    /// Java PlaceholderAPI's `Cacheable`.
    ///
    /// # Errors
    /// Returns [`PieError`] if the provider cannot be reached, refuses, or the
    /// namespace or a name is malformed or reserved. A namespace containing an
    /// underscore is malformed, because the namespace of `%a_b%` is everything
    /// before the first underscore.
    pub async fn register_expansion(
        &self,
        namespace: &str,
        names: &[&str],
        cache: Cache,
    ) -> Result<Registered, PieError> {
        let success = self
            .send(&Request::RegisterExpansion {
                namespace: check_length(namespace, MAX_ID_LENGTH)?,
                placeholders: names
                    .iter()
                    .map(|name| check_length(name, MAX_ID_LENGTH))
                    .collect::<Result<Vec<_>, _>>()?,
                cache,
            })
            .await?;
        match success {
            Success::RegisteredExpansion {
                placeholders,
                cache,
                ..
            } => Ok(Registered {
                placeholders,
                cache,
            }),
            _ => Err(PieError::Mismatched {
                provider: self.provider.clone(),
                operation: "register_expansion",
            }),
        }
    }

    /// Gives up every namespace this plugin claimed.
    ///
    /// # Errors
    /// Returns [`PieError`] if the provider cannot be reached or refuses.
    pub async fn unregister_expansion(&self) -> Result<Vec<String>, PieError> {
        let success = self.send(&Request::UnregisterExpansion).await?;
        match success {
            Success::Unregistered { namespaces } => Ok(namespaces),
            _ => Err(PieError::Mismatched {
                provider: self.provider.clone(),
                operation: "unregister_expansion",
            }),
        }
    }
}

/// Rejects a value over `limit`. It does not clip it: a caller that sends a
/// 500-character viewer gets an error, never a silently shortened one.
fn check_length(value: &str, limit: usize) -> Result<String, PieError> {
    if value.len() > limit {
        return Err(PieError::Unencodable(ProtocolError::TooLong {
            field: value.to_string(),
            limit,
        }));
    }
    Ok(value.to_string())
}

/// Validates a batch before it is sent.
///
/// `set_placeholders` has always length-checked its one line; this path did not
/// check at all, which is how a 40 KiB line got sent and then dropped by the
/// provider, shortening `results` relative to the request.
fn check_lines(lines: &[(&str, &str)]) -> Result<Vec<Line>, PieError> {
    lines
        .iter()
        .map(|(viewer, text)| {
            Ok(Line {
                viewer: Some(check_length(viewer, MAX_ID_LENGTH)?),
                text: check_length(text, MAX_TEXT_LENGTH)?,
            })
        })
        .collect()
}

/// [`check_lines`], for the integration tests only.
///
/// So a consumer cannot build a `Line` around the check and skip it, which is how
/// the batch path ended up with no check at all.
#[cfg(feature = "test-internals")]
pub fn check_lines_for_testing(lines: &[(&str, &str)]) -> Result<Vec<Line>, PieError> {
    check_lines(lines)
}

/// Turns an incoming `on_request` message into a reply.
///
/// An expansion author wires this into `Plugin::handle_ipc_message` and returns
/// [`None`] from `resolve` to decline, which leaves the placeholder in the
/// text. Anything that is not an `on_request` message is answered as a refusal
/// so a misrouted message is visible rather than silent.
///
/// The provider calls this **synchronously from inside its own IPC handler**, so
/// do not call back into the provider from `resolve`. Reaching for a
/// [`PieClient`] there re-enters the provider while it is still inside the call
/// that invoked you, and it will deadlock.
///
/// # Errors
/// Returns [`ProtocolError`] if the message cannot be read or the reply cannot
/// be encoded.
pub fn answer(
    message: &[u8],
    resolve: impl FnOnce(RequestContext<'_>) -> Option<String>,
) -> Result<Vec<u8>, ProtocolError> {
    let reply = match decode_request(message) {
        Ok(Request::OnRequest {
            namespace,
            id,
            name,
            viewer,
            argument,
        }) => {
            let value = resolve(RequestContext {
                namespace: &namespace,
                id: &id,
                name: &name,
                viewer: viewer.as_deref(),
                argument: argument.as_deref(),
            });
            Response::success(Success::OnRequest { value })
        }
        Ok(other) => {
            let op = serde_json::to_value(other)
                .ok()
                .and_then(|value| {
                    value
                        .get("op")
                        .and_then(|op| op.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "an unnamed operation".to_string());
            Response::failure(format!("unknown op '{op}'"))
        }
        Err(error) => Response::from_error(error),
    };
    encode(&reply)
}
