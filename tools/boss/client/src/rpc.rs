//! Typed calls reuse the existing correlation, reconnect and replay path.

use boss_protocol::{FrontendEvent, rpc::RpcRequest};

/// Preserve transport failures and wire refusals for the caller's existing presentation.
#[derive(Debug)]
pub enum RpcCallError {
    Transport(anyhow::Error),
    Reply(Box<FrontendEvent>),
}

impl std::fmt::Display for RpcCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "{error:#}"),
            Self::Reply(event) => write!(f, "unexpected engine reply: {}", event.variant_label()),
        }
    }
}

impl std::error::Error for RpcCallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error.as_ref()),
            Self::Reply(_) => None,
        }
    }
}

impl super::BossClient {
    pub async fn call<R: RpcRequest>(&mut self, request: R) -> Result<R::Reply, RpcCallError> {
        let reply = self
            .send_request(&request.into())
            .await
            .map_err(RpcCallError::Transport)?;
        R::Reply::try_from(reply).map_err(RpcCallError::Reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BossClient;
    use boss_protocol::{FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope, rpc};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn typed_calls_share_the_wire_and_correlation_path_with_legacy_calls() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut client = BossClient::from_stream(client, "fixture".into(), None);
        let server = tokio::spawn(async move {
            let mut stream = BufReader::new(server);
            for (expected, event) in [
                (
                    serde_json::json!({"type":"list_ideas", "product_id":"product"}),
                    FrontendEvent::IdeasList {
                        product_id: "product".into(),
                        ideas: vec![],
                    },
                ),
                (
                    serde_json::json!({"type":"list_products"}),
                    FrontendEvent::ProductsList { products: vec![] },
                ),
            ] {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
                assert_eq!(serde_json::to_value(&request.payload).unwrap(), expected);
                // Unrelated pushes must not become the typed response.
                let push = FrontendEventEnvelope::push(FrontendEvent::WorkError { message: "push".into() });
                let reply = FrontendEventEnvelope::response(request.request_id, event);
                for envelope in [push, reply] {
                    stream
                        .get_mut()
                        .write_all(format!("{}\n", serde_json::to_string(&envelope).unwrap()).as_bytes())
                        .await
                        .unwrap();
                }
            }
        });
        let reply = client
            .call(rpc::ListIdeas {
                product_id: "product".into(),
                status: None,
            })
            .await
            .unwrap();
        assert_eq!(reply.product_id, "product");
        assert!(reply.ideas.is_empty());
        assert!(
            matches!(client.send_request(&FrontendRequest::ListProducts).await.unwrap(), FrontendEvent::ProductsList { products } if products.is_empty())
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refusals_and_unexpected_replies_keep_the_original_payload() {
        for event in [
            FrontendEvent::WorkError {
                message: "unknown idea: missing".into(),
            },
            FrontendEvent::Error {
                message: "failed".into(),
            },
            FrontendEvent::ProductsList { products: vec![] },
        ] {
            let expected = serde_json::to_value(&event).unwrap();
            let (client, server) = UnixStream::pair().unwrap();
            let mut client = BossClient::from_stream(client, "fixture".into(), None);
            let server = tokio::spawn(async move {
                let mut stream = BufReader::new(server);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
                let reply = FrontendEventEnvelope::response(request.request_id, event);
                stream
                    .get_mut()
                    .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                    .await
                    .unwrap();
            });
            let error = client.call(rpc::GetIdea { id: "missing".into() }).await.unwrap_err();
            let RpcCallError::Reply(event) = error else {
                panic!("wire reply must not become a transport error")
            };
            assert_eq!(serde_json::to_value(event).unwrap(), expected);
            server.await.unwrap();
        }
    }

    #[test]
    fn typed_routing_preserves_pre_dispatch_guards_and_legacy_fallbacks() {
        let route = |request, intercepted| {
            boss_protocol::dispatch_rpcs! { request;
                before { _ if intercepted => "intercepted".to_owned(), }
                typed {
                    ListProducts => |_| "products".to_owned(),
                    ListIdeas => |request: rpc::ListIdeas| request.product_id,
                    GetReviewYieldReport => |request: rpc::GetReviewYieldReport| request.0.experiment.unwrap(),
                }
                legacy { _ => "legacy".to_owned(), }
            }
        };
        assert_eq!(route(FrontendRequest::ListProducts, true), "intercepted");
        assert_eq!(route(FrontendRequest::ListProducts, false), "products");
        assert_eq!(
            route(
                rpc::ListIdeas {
                    product_id: "ideas".into(),
                    status: None
                }
                .into(),
                false
            ),
            "ideas"
        );
        assert_eq!(
            route(
                rpc::GetReviewYieldReport(boss_protocol::ReviewYieldRequest {
                    since_epoch_s: 1,
                    until_epoch_s: 2,
                    experiment: Some("experiment".into()),
                })
                .into(),
                false
            ),
            "experiment"
        );
        assert_eq!(route(FrontendRequest::GetEngineVersion, false), "legacy");
    }
}
