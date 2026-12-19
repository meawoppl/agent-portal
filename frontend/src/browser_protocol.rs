//! Browser sockets must negotiate before callers can expose a mutation sender.
//! A successful config response without metadata is the sole legacy fallback;
//! silence, failed fetches and timed-out acks never authorize commands.
use crate::portal_client::PortalClient;
use crate::utils::On401;
use shared::{AppConfig, ClientEndpoint, ClientToServer, ServerToClient};

#[derive(Debug)]
pub(crate) struct ConnectError {
    pub message: String,
    pub retryable: bool,
}

impl ConnectError {
    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
    fn incompatible(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

/// A negotiated socket, the server's config, and the capabilities the server
/// acknowledged (empty for a server that predates negotiation).
pub(crate) type Negotiated = (
    ws_bridge::yew_client::Connection<ClientEndpoint>,
    AppConfig,
    Vec<String>,
);

pub(crate) async fn connect(
    portal: &PortalClient,
    capabilities: &[&str],
    mut on_seed: impl FnMut(ServerToClient),
) -> Result<Negotiated, ConnectError> {
    // Use the originating PortalClient, preserving linked-account auth headers.
    let config = portal.fetch_json::<AppConfig>("/api/config", On401::Ignore)
        .await.map_err(|e| ConnectError::transient(format!("Could not check Portal compatibility: {e}. Reconnecting after the server is available.")))?;
    shared::protocol::check_protocol_version(config.protocol_version, "server")
        .map_err(ConnectError::incompatible)?;
    let endpoint = portal
        .socket_url()
        .await
        .map_err(|e| ConnectError::transient(format!("Portal authorization failed: {e}")))?;
    let mut socket = ws_bridge::yew_client::connect_to::<ClientEndpoint>(&endpoint)
        .map_err(|e| ConnectError::transient(format!("Portal connection failed: {e}")))?;
    if config.protocol_version.is_none() {
        return Ok((socket, config, Vec::new()));
    }
    socket
        .send(ClientToServer::Hello {
            protocol_version: shared::protocol::PROTOCOL_VERSION,
            capabilities: capabilities.iter().map(|name| (*name).to_owned()).collect(),
        })
        .await
        .map_err(|e| {
            ConnectError::transient(format!("Could not negotiate Portal compatibility: {e}"))
        })?;
    let acknowledged = {
        let negotiation = async {
            loop {
                if let Some(acknowledged) = handshake_frame(socket.recv().await, &mut on_seed)? {
                    return Ok(acknowledged);
                }
            }
        };
        let timeout = gloo::timers::future::TimeoutFuture::new(10_000);
        futures_util::pin_mut!(negotiation, timeout);
        match futures_util::future::select(negotiation, timeout).await {
            futures_util::future::Either::Left((result, _)) => result?,
            futures_util::future::Either::Right(_) => {
                return Err(ConnectError::transient(concat!(
                    "Portal compatibility confirmation timed out. ",
                    "Reconnect after checking the server; no commands were sent."
                )));
            }
        }
    };

    Ok((socket, config, acknowledged))
}

/// Only an explicit compatible acknowledgement opens the command gate, and
/// yields the capabilities the server acknowledged. Seed frames are delivered
/// but never imply readiness; lost transport retries.
fn handshake_frame(
    frame: Option<Result<ServerToClient, ws_bridge::RecvError>>,
    on_seed: &mut impl FnMut(ServerToClient),
) -> Result<Option<Vec<String>>, ConnectError> {
    let frame = frame
        .ok_or_else(|| {
            ConnectError::transient("Portal closed before confirming compatibility. Reconnecting.")
        })?
        .map_err(|e| ConnectError::transient(format!("Invalid Portal handshake: {e}")))?;
    if let ServerToClient::HelloAck {
        protocol_version,
        capabilities,
        success,
        error,
    } = frame
    {
        shared::protocol::check_protocol_version(Some(protocol_version), "server")
            .map_err(ConnectError::incompatible)?;
        if !success {
            return Err(ConnectError::incompatible(error.unwrap_or_else(|| "Portal rejected compatibility negotiation. Update the browser and server to compatible releases.".into())));
        }
        return Ok(Some(capabilities));
    }
    on_seed(frame);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_snapshots_do_not_authorize_commands_and_closed_transport_retries() {
        let mut seeds = Vec::new();
        assert!(
            handshake_frame(Some(Ok(ServerToClient::SessionProgressReset)), &mut |v| {
                seeds.push(v)
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(seeds.len(), 1);
        let error = handshake_frame(None, &mut |_| panic!("no seed")).unwrap_err();
        assert!(error.retryable);
        let error = handshake_frame(Some(Err(ws_bridge::RecvError::Closed)), &mut |_| {
            panic!("no seed")
        })
        .unwrap_err();
        assert!(error.retryable);
    }

    #[test]
    fn success_does_not_override_skew_and_rejection_is_fatal() {
        let offered = vec![shared::protocol::CLIENT_CAPABILITY_SESSION_SUBSCRIPTIONS.to_string()];
        for (major, success, accepted) in [(1, true, true), (2, true, false), (1, false, false)] {
            let result = handshake_frame(
                Some(Ok(ServerToClient::HelloAck {
                    protocol_version: major,
                    capabilities: offered.clone(),
                    success,
                    error: None,
                })),
                &mut |_| panic!("ack is not a seed"),
            );
            if accepted {
                assert_eq!(result.unwrap(), Some(offered.clone()));
            } else {
                assert!(!result.unwrap_err().retryable);
            }
        }
    }
}
