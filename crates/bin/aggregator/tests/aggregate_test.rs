use std::{str::FromStr, sync::Arc, time::Duration};

#[allow(deprecated)]
use graph_tally_aggregator::grpc::v2;
use graph_tally_aggregator::{
    grpc::graph_tally::{graph_tally_aggregator_client::GraphTallyAggregatorClient, RavRequest},
    server,
    signers::SignerRegistry,
};
use graph_tally_core::{graph_tally_eip712_domain, signed_message::Eip712SignedMessage};
use graph_tally_graph::Receipt;
use thegraph_core::alloy::{
    primitives::{Address, FixedBytes},
    signers::local::PrivateKeySigner,
};
use tonic::codec::CompressionEncoding;

#[tokio::test]
#[allow(deprecated)]
async fn aggregation_test() {
    let domain_separator = graph_tally_eip712_domain(1, Address::ZERO);

    let wallet = PrivateKeySigner::random();
    // The registry is keyed by payer, so it has to be known before the server starts.
    let payer = Address::from_str("0xabababababababababababababababababababab").unwrap();

    let max_request_body_size = 1024 * 100;
    let max_response_body_size = 1024 * 100;

    let (join_handle, local_addr) = server::run_server(
        0,
        Arc::new(SignerRegistry::build([(payer, wallet.clone())], []).unwrap()),
        domain_separator.clone(),
        max_request_body_size,
        max_response_body_size,
        Duration::from_secs(60),
        None,
    )
    .await
    .unwrap();

    let endpoint = format!("http://127.0.0.1:{}", local_addr.port());

    let mut client = GraphTallyAggregatorClient::connect(endpoint.clone())
        .await
        .unwrap()
        .send_compressed(CompressionEncoding::Zstd);

    let collection_id = FixedBytes::from([0xab; 32]);
    let data_service = Address::from_str("0xdeaddeaddeaddeaddeaddeaddeaddeaddeaddead").unwrap();
    let service_provider = Address::from_str("0xbeefbeefbeefbeefbeefbeefbeefbeefbeefbeef").unwrap();

    // Create receipts
    let mut receipts = Vec::new();
    for value in 50..60 {
        receipts.push(
            Eip712SignedMessage::new(
                &domain_separator,
                Receipt::new(collection_id, payer, data_service, service_provider, value).unwrap(),
                &wallet,
            )
            .unwrap(),
        );
    }

    let rav_request = RavRequest::new(receipts.clone(), None);
    let res = client.aggregate_receipts(rav_request).await.unwrap();
    let signed_rav: graph_tally_graph::SignedRav = res.into_inner().signed_rav().unwrap();

    // The legacy service must keep answering existing tap-agents with the same RAV.
    let mut legacy_client = v2::tap_aggregator_client::TapAggregatorClient::connect(endpoint)
        .await
        .unwrap()
        .send_compressed(CompressionEncoding::Zstd);

    let legacy_request = v2::RavRequest::new(receipts, None);
    let res = legacy_client
        .aggregate_receipts(legacy_request)
        .await
        .unwrap();
    let legacy_signed_rav: graph_tally_graph::SignedRav = res.into_inner().signed_rav().unwrap();

    assert_eq!(signed_rav, legacy_signed_rav);
    join_handle.abort();
}
