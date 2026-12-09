//! The request timeout bounds gRPC requests and is answered with a gRPC status, and requests
//! still uploading their bodies do not count against the verification queue bound.

use std::{sync::Arc, time::Duration};

use graph_tally_aggregator::{
    grpc::graph_tally::{
        graph_tally_aggregator_client::GraphTallyAggregatorClient, RavRequest, RavResponse,
    },
    server,
    signers::SignerRegistry,
};
use graph_tally_core::{graph_tally_eip712_domain, signed_message::Eip712SignedMessage};
use graph_tally_graph::Receipt;
use thegraph_core::alloy::{
    primitives::{Address, FixedBytes},
    signers::local::PrivateKeySigner,
};
use tokio::task::JoinHandle;
use tonic::{
    codegen::http::uri::PathAndQuery,
    transport::{Channel, Endpoint},
    Code, Request, Status,
};

struct Aggregator {
    channel: Channel,
    /// A small valid request, answered at once when admitted.
    request: RavRequest,
    server: JoinHandle<()>,
}

async fn start(max_pending_verifications: usize, request_timeout: Duration) -> Aggregator {
    let domain = graph_tally_eip712_domain(1, Address::ZERO);
    let wallet = PrivateKeySigner::random();
    let payer = Address::repeat_byte(0xab);
    let (server, addr) = server::run_server(
        0,
        Arc::new(SignerRegistry::build([(payer, wallet.clone())], []).unwrap()),
        domain.clone(),
        1 << 20,
        1 << 20,
        32,
        max_pending_verifications,
        request_timeout,
        None,
    )
    .await
    .unwrap();
    let channel = Endpoint::from_shared(format!("http://127.0.0.1:{}", addr.port()))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let receipt = Eip712SignedMessage::new(
        &domain,
        Receipt::new(
            FixedBytes::repeat_byte(0xab),
            payer,
            Address::repeat_byte(0xde),
            Address::repeat_byte(0xbe),
            42,
        )
        .unwrap(),
        &wallet,
    )
    .unwrap();
    Aggregator {
        channel,
        request: RavRequest::new(vec![receipt], None),
        server,
    }
}

/// An AggregateReceipts call whose request message never arrives, like an upload stalled on
/// flow control. It holds its slot until the server times it out or the client cancels it.
async fn stalled_call(channel: Channel) -> Result<RavResponse, Status> {
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.unwrap();
    grpc.client_streaming(
        Request::new(futures_util::stream::pending::<RavRequest>()),
        PathAndQuery::from_static("/graph_tally.GraphTallyAggregator/AggregateReceipts"),
        tonic_prost::ProstCodec::default(),
    )
    .await
    .map(tonic::Response::into_inner)
}

#[tokio::test]
async fn stalled_uploads_do_not_hold_up_other_requests() {
    let aggregator = start(1, Duration::from_secs(60)).await;

    let _stalled: Vec<_> = (0..4)
        .map(|_| tokio::spawn(stalled_call(aggregator.channel.clone())))
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut client = GraphTallyAggregatorClient::new(aggregator.channel.clone());
    tokio::time::timeout(
        Duration::from_secs(10),
        client.aggregate_receipts(aggregator.request.clone()),
    )
    .await
    .expect("the request waited for the stalled uploads")
    .expect("the request was refused while only uploads were in flight");

    aggregator.server.abort();
}

#[tokio::test]
async fn requests_past_the_timeout_end_with_deadline_exceeded() {
    let aggregator = start(4, Duration::from_millis(200)).await;

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        stalled_call(aggregator.channel.clone()),
    )
    .await
    .expect("the request timeout did not end the call");
    assert_eq!(result.unwrap_err().code(), Code::DeadlineExceeded);

    aggregator.server.abort();
}
