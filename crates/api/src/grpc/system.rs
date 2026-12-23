use tonic::{Request, Response, Status};

use crate::grpc::{
    error::map_core_error,
    system_proto::{StatusRequest, StatusResponse, system_service_server::SystemService},
};

pub(crate) struct GrpcSystemService;

impl GrpcSystemService {
    pub(crate) fn new() -> Self {
        Self
    }
}

#[tonic::async_trait]
impl SystemService for GrpcSystemService {
    async fn status(&self, request: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
        let response = handler::status(request.into_inner()).await.map_err(map_core_error)?;
        Ok(Response::new(response))
    }
}

pub(crate) mod handler {
    use bb_core::Error;

    use crate::grpc::system_proto::{StatusRequest, StatusResponse};

    pub(crate) async fn status(_request: StatusRequest) -> Result<StatusResponse, Error> {
        Ok(StatusResponse { status: "Running".to_string() })
    }
}

#[cfg(test)]
mod tests {
    use tonic::Request;

    use super::{GrpcSystemService, handler};
    use crate::grpc::system_proto::{StatusRequest, system_service_server::SystemService};

    // ===================
    // Tests: handler::status
    // ===================
    #[tokio::test]
    async fn test_handler_status_success() {
        let request = StatusRequest {};

        let result = handler::status(request).await.unwrap();

        assert_eq!(result.status, "Running");
    }

    // ===================
    // Tests: GrpcSystemService trait implementation
    // ===================
    #[tokio::test]
    async fn test_grpc_service_status() {
        let service = GrpcSystemService::new();

        let request = Request::new(StatusRequest {});

        let response = service.status(request).await.unwrap();
        let status_response = response.into_inner();

        assert_eq!(status_response.status, "Running");
    }
}

pub mod api {
    use std::time::Duration;

    use bb_core::Error;
    use tonic::transport::{Channel, ClientTlsConfig};

    use crate::{
        ApiError,
        error::{error_chain, status_chain},
        grpc::system_proto::{StatusRequest, StatusResponse, system_service_client::SystemServiceClient},
    };

    /// How long connecting may take, including DNS and TLS.
    const CONNECT_LIMIT: Duration = Duration::from_secs(3);

    /// How long the whole call may take, including connecting.
    const TOTAL_LIMIT: Duration = Duration::from_secs(10);

    /// Asks the server at `host:port` for its status.
    ///
    /// A `host` without a scheme means `http://`; `https://` uses TLS. It may end
    /// in `/`, but must not contain a path or query.
    pub async fn status(host: &str, port: u16) -> Result<String, Error> {
        status_within(host, port, CONNECT_LIMIT, TOTAL_LIMIT).await
    }

    async fn status_within(host: &str, port: u16, connect_limit: Duration, total_limit: Duration) -> Result<String, Error> {
        let (scheme, authority) = host.split_once("://").unwrap_or(("http", host));
        let authority = authority.trim_end_matches('/');
        // The port is appended, so after a path or query it would be ignored.
        if authority.contains(['/', '?']) {
            return Err(ApiError::AddressParse(format!("{host}: the host must not contain a path or query")).into());
        }
        let address = format!("{scheme}://{authority}:{port}");

        tokio::time::timeout(total_limit, call_status(&address, connect_limit))
            .await
            .map_err(|_elapsed| ApiError::Timeout {
                action: format!("no answer from {address}"),
                limit: total_limit,
            })?
    }

    async fn call_status(address: &str, connect_limit: Duration) -> Result<String, Error> {
        let endpoint = Channel::from_shared(address.to_owned()).map_err(|e| client_error(address, &error_chain(&e)))?;
        // The parsed scheme is lower case however it was typed.
        let endpoint = if endpoint.uri().scheme_str() == Some("https") {
            let tls = ClientTlsConfig::new().with_native_roots();
            endpoint.tls_config(tls).map_err(|e| client_error(address, &error_chain(&e)))?
        } else {
            endpoint
        };

        let channel = tokio::time::timeout(connect_limit, endpoint.connect())
            .await
            .map_err(|_elapsed| ApiError::Timeout {
                action: format!("timed out connecting to {address}"),
                limit: connect_limit,
            })?
            .map_err(|e| client_error(address, &error_chain(&e)))?;

        let response: StatusResponse = SystemServiceClient::new(channel)
            .status(tonic::Request::new(StatusRequest {}))
            .await
            .map_err(|status| client_error(address, &status_chain(&status)))?
            .into_inner();

        Ok(response.status)
    }

    fn client_error(address: &str, cause: &str) -> Error {
        ApiError::GrpcClient(format!("{address}: {cause}")).into()
    }

    #[cfg(test)]
    mod tests {
        use std::time::Duration;

        use tokio::net::TcpListener;
        use tonic::transport::{Server, server::TcpIncoming};

        use super::{status, status_within};
        use crate::grpc::{system::GrpcSystemService, system_proto::system_service_server::SystemServiceServer};

        const SHORT: Duration = Duration::from_secs(1);
        const LONG: Duration = Duration::from_secs(30);

        async fn bind() -> (TcpListener, u16) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            (listener, port)
        }

        async fn running_server() -> u16 {
            let (listener, port) = bind().await;
            tokio::spawn(
                Server::builder()
                    .add_service(SystemServiceServer::new(GrpcSystemService::new()))
                    .serve_with_incoming(TcpIncoming::from(listener)),
            );

            port
        }

        /// Accepts connections, holds them open and never sends a byte.
        async fn silent_server() -> u16 {
            let (listener, port) = bind().await;
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    held.push(stream);
                }
            });

            port
        }

        /// Fails the test, rather than hanging it, when no limit applies.
        async fn guarded<T>(call: impl Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(5), call).await.expect("the call hung")
        }

        #[tokio::test]
        async fn bare_host_reaches_the_server() {
            let port = running_server().await;

            let response = guarded(status("127.0.0.1", port)).await;

            assert_eq!(response.map_err(|e| e.to_string()), Ok("Running".to_string()));
        }

        #[tokio::test]
        async fn http_host_reaches_the_server() {
            let port = running_server().await;

            let response = guarded(status("http://127.0.0.1", port)).await;

            assert_eq!(response.map_err(|e| e.to_string()), Ok("Running".to_string()));
        }

        #[tokio::test]
        async fn scheme_is_matched_in_any_case() {
            let port = running_server().await;

            let response = guarded(status("HTTP://127.0.0.1", port)).await;

            assert_eq!(response.map_err(|e| e.to_string()), Ok("Running".to_string()));
        }

        #[tokio::test]
        async fn silent_server_hits_the_total_limit() {
            let port = silent_server().await;

            let error = guarded(status_within("http://127.0.0.1", port, LONG, SHORT)).await.unwrap_err().to_string();

            assert!(error.contains(&format!("no answer from http://127.0.0.1:{port} after 1s")), "{error}");
        }

        #[tokio::test]
        async fn stalled_tls_handshake_hits_the_connect_limit() {
            let port = silent_server().await;

            let error = guarded(status_within("https://127.0.0.1", port, SHORT, LONG)).await.unwrap_err().to_string();

            assert!(error.contains(&format!("timed out connecting to https://127.0.0.1:{port} after 1s")), "{error}");
        }

        #[tokio::test]
        async fn uppercase_https_uses_tls() {
            let port = silent_server().await;

            let error = guarded(status_within("HTTPS://127.0.0.1", port, SHORT, LONG)).await.unwrap_err().to_string();

            assert!(error.contains("timed out connecting to"), "{error}");
        }

        #[tokio::test]
        async fn refused_connection_names_its_cause() {
            let (listener, port) = bind().await;
            drop(listener);

            let error = guarded(status("127.0.0.1", port)).await.unwrap_err().to_string();

            assert!(error.contains(&format!("gRPC client error: http://127.0.0.1:{port}: ")), "{error}");
            assert!(error.contains("Connection refused"), "{error}");
        }

        #[tokio::test]
        async fn host_with_a_port_shows_the_address_tried() {
            let error = guarded(status("127.0.0.1:8443", 8081)).await.unwrap_err().to_string();

            assert!(error.contains("gRPC client error: http://127.0.0.1:8443:8081: "), "{error}");
        }

        #[tokio::test]
        async fn trailing_slash_keeps_the_port() {
            let port = running_server().await;

            for host in ["127.0.0.1/", "http://127.0.0.1/"] {
                let response = guarded(status(host, port)).await;

                assert_eq!(response.map_err(|e| e.to_string()), Ok("Running".to_string()), "{host}");
            }
        }

        #[tokio::test]
        async fn host_with_a_path_or_query_is_rejected() {
            let port = running_server().await;

            for host in ["http://127.0.0.1/path", "127.0.0.1?query"] {
                let error = guarded(status(host, port)).await.unwrap_err().to_string();

                assert!(error.contains(host), "{error}");
                assert!(error.contains("must not contain a path or query"), "{error}");
            }
        }
    }
}
