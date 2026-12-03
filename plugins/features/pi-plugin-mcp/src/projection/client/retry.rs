//! Pi connection retry policy over typed raw-peer failures, never formatted error matching.
use super::*;

const CONNECT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(250), Duration::from_millis(1000)];

#[derive(Debug)]
pub(super) struct ConnectionFailure {
    pub error: McpError,
    pub transient_http: bool,
}

impl From<McpError> for ConnectionFailure {
    fn from(error: McpError) -> Self {
        Self {
            error,
            transient_http: false,
        }
    }
}

impl ConnectionFailure {
    pub(super) fn handshake(error: McpError, cause: &McpPeerError) -> Self {
        Self {
            error,
            transient_http: transient_peer(cause),
        }
    }
}

fn transient_peer(error: &McpPeerError) -> bool {
    matches!(error, McpPeerError::Http(failure) if failure.transient())
}

#[cfg(test)]
fn transient_status(status: http::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429)
        || status.is_server_error() && status != http::StatusCode::NOT_IMPLEMENTED
}

pub(super) async fn connect_discovered(
    config: McpServerConfig,
    options: McpConnectionOptions,
    auth: McpClientAuth,
) -> Result<(Arc<McpConnection>, Vec<McpToolSpec>), McpError> {
    let http = matches!(config.transport, McpTransport::Http { .. });
    for attempt in 0..=CONNECT_RETRY_DELAYS.len() {
        match discover_once(config.clone(), options.clone(), auth.clone()).await {
            Ok(result) => return Ok(result),
            Err(failure) => {
                let Some(delay) = CONNECT_RETRY_DELAYS
                    .get(attempt)
                    .filter(|_| http && failure.transient_http)
                else {
                    return Err(failure.error);
                };
                tokio::time::sleep(*delay).await;
            }
        }
    }
    unreachable!("the last attempt always returns")
}

async fn discover_once(
    config: McpServerConfig,
    options: McpConnectionOptions,
    auth: McpClientAuth,
) -> Result<(Arc<McpConnection>, Vec<McpToolSpec>), ConnectionFailure> {
    let server = connect_server(config, options, auth).await?;
    let tools = if server.metadata().capabilities().tools() {
        match server.list_tools(CONNECT_TIMEOUT).await {
            Ok(tools) => tools,
            Err(cause) => {
                let transient_http = transient_peer(&cause);
                server.handler.stderr.finish().await;
                return Err(ConnectionFailure {
                    error: McpError::ListTools {
                        server: server.name.clone(),
                        message: server
                            .handler
                            .stderr
                            .message("server rejected discovery or the connection closed"),
                    },
                    transient_http,
                });
            }
        }
    } else {
        Vec::new()
    };
    Ok((server, tools))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_classification_is_exact() {
        for code in 100..=599 {
            assert_eq!(
                transient_status(http::StatusCode::from_u16(code).unwrap()),
                matches!(code, 408 | 429 | 500 | 502..=599),
                "{code}"
            );
        }
    }
}
