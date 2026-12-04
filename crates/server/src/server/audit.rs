//! Audit trail of what changes the results other builds trust: who wrote
//! each Action Cache entry, which credential registered each worker, and
//! every gRPC call refused by authentication.
//!
//! Each record is an `info` event with target [`TARGET`] and an `event`
//! field, so `RUST_LOG=...,rbe_audit=info` keeps it however quiet the rest of
//! the server is.

use axum::http::Extensions;
use tonic::transport::server::TcpConnectInfo;
use tonic::Request;

use rbe_core::principal::Principal;

pub const TARGET: &str = "rbe_audit";

/// The name of the credential that sent `request`, or `anonymous` when gRPC
/// authentication is off.
pub fn principal_of<T>(request: &Request<T>) -> String {
    request
        .extensions()
        .get::<Principal>()
        .map_or_else(|| "anonymous".to_string(), |p| p.name.clone())
}

/// The address the connection came from, or `unknown`.
pub fn peer(extensions: &Extensions) -> String {
    extensions
        .get::<TcpConnectInfo>()
        .and_then(TcpConnectInfo::remote_addr)
        .map_or_else(|| "unknown".to_string(), |addr| addr.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbe_core::principal::Role;

    #[test]
    fn a_request_without_a_principal_is_anonymous() {
        assert_eq!(principal_of(&Request::new(())), "anonymous");
    }

    #[test]
    fn a_request_names_the_principal_the_auth_layer_attached() {
        let mut request = Request::new(());
        request.extensions_mut().insert(Principal {
            role: Role::Client,
            name: "static:0a1b2c3d".to_string(),
            membership: rbe_core::tenant::Membership::Unscoped,
            sandboxes: false,
        });
        assert_eq!(principal_of(&request), "static:0a1b2c3d");
    }

    #[test]
    fn a_peer_without_connect_info_is_unknown() {
        assert_eq!(peer(&Extensions::new()), "unknown");
    }
}
