use std::{fmt::Debug, sync::Arc, time::Duration};

use anyhow::Result;
use axum::Router;
use hyper::StatusCode;
use lazy_static::lazy_static;
use log::{error, info};
use prometheus::{register_counter, register_int_counter, Counter, IntCounter};
use thegraph_core::alloy::{dyn_abi::Eip712Domain, primitives::Address};
use tokio::{net::TcpListener, signal, task::JoinHandle};
use tonic::{codec::CompressionEncoding, service::Routes, Request, Response, Status};
use tower::make::Shared;
use tower_http::timeout::TimeoutLayer;

#[allow(deprecated)]
use crate::grpc::v2;
use crate::{aggregator, grpc::graph_tally, signers::SignerRegistry};

// Register the metrics into the global metrics registry.
lazy_static! {
    static ref AGGREGATION_SUCCESS_COUNTER: IntCounter = register_int_counter!(
        "aggregation_success_count",
        "Number of successful receipt aggregation requests."
    )
    .unwrap();
    static ref AGGREGATION_FAILURE_COUNTER: IntCounter = register_int_counter!(
        "aggregation_failure_count",
        "Number of failed receipt aggregation requests (for any reason)."
    )
    .unwrap();
    static ref TOTAL_AGGREGATED_RECEIPTS: IntCounter = register_int_counter!(
        "total_aggregated_receipts",
        "Total number of receipts successfully aggregated."
    )
    .unwrap();
// Using float for the GRT value because it can somewhat easily exceed the maximum value of int64.
    static ref TOTAL_GRT_AGGREGATED: Counter = register_counter!(
        "total_aggregated_grt",
        "Total successfully aggregated GRT value (wei)."
    )
    .unwrap();
    static ref KAFKA_PUBLISH_SUCCESS_COUNTER: IntCounter = register_int_counter!(
        "kafka_publish_success_total",
        "Number of successful Kafka publish attempts for RAV records."
    )
    .unwrap();
    static ref KAFKA_PUBLISH_FAILURE_COUNTER: IntCounter = register_int_counter!(
        "kafka_publish_failure_total",
        "Number of failed Kafka publish attempts for RAV records."
    )
    .unwrap();
}

#[derive(Clone)]
struct RpcImpl {
    // Shared rather than cloned per request: it holds private keys, and cloning them into
    // every connection handler serves no purpose.
    signers: Arc<SignerRegistry>,
    domain_separator: Eip712Domain,
    kafka: Option<rdkafka::producer::ThreadedProducer<rdkafka::producer::DefaultProducerContext>>,
}

#[allow(deprecated)]
#[tonic::async_trait]
impl v2::tap_aggregator_server::TapAggregator for RpcImpl {
    async fn aggregate_receipts(
        &self,
        request: Request<v2::RavRequest>,
    ) -> Result<Response<v2::RavResponse>, Status> {
        let rav_request = request.into_inner();
        let receipts: Vec<graph_tally_graph::SignedReceipt> = rav_request
            .receipts
            .into_iter()
            .map(TryFrom::try_from)
            .collect::<Result<_, _>>()
            .map_err(|_| Status::invalid_argument("Error while getting list of signed_receipts"))?;

        let previous_rav = rav_request
            .previous_rav
            .map(TryFrom::try_from)
            .transpose()
            .map_err(|_| Status::invalid_argument("Error while getting previous rav"))?;

        let receipts_grt: u128 = receipts.iter().map(|r| r.message.value).sum();
        let receipts_count: u64 = receipts.len() as u64;

        match aggregator::check_and_aggregate_receipts(
            &self.domain_separator,
            receipts.as_slice(),
            previous_rav,
            &self.signers,
        ) {
            Ok(res) => {
                TOTAL_GRT_AGGREGATED.inc_by(receipts_grt as f64);
                TOTAL_AGGREGATED_RECEIPTS.inc_by(receipts_count);
                AGGREGATION_SUCCESS_COUNTER.inc();
                if let Some(kafka) = &self.kafka {
                    produce_kafka_records(
                        kafka,
                        &res.message.payer,
                        &res.message.collectionId,
                        res.message.valueAggregate,
                    );
                }

                let response = v2::RavResponse {
                    rav: Some(res.into()),
                };
                Ok(Response::new(response))
            }
            Err(e) => {
                AGGREGATION_FAILURE_COUNTER.inc();
                Err(Status::failed_precondition(e.to_string()))
            }
        }
    }
}

#[tonic::async_trait]
impl graph_tally::graph_tally_aggregator_server::GraphTallyAggregator for RpcImpl {
    async fn aggregate_receipts(
        &self,
        request: Request<graph_tally::RavRequest>,
    ) -> Result<Response<graph_tally::RavResponse>, Status> {
        let rav_request = request.into_inner();
        let receipts: Vec<graph_tally_graph::SignedReceipt> = rav_request
            .receipts
            .into_iter()
            .map(TryFrom::try_from)
            .collect::<Result<_, _>>()
            .map_err(|_| Status::invalid_argument("Error while getting list of signed_receipts"))?;

        let previous_rav = rav_request
            .previous_rav
            .map(TryFrom::try_from)
            .transpose()
            .map_err(|_| Status::invalid_argument("Error while getting previous rav"))?;

        let receipts_grt: u128 = receipts.iter().map(|r| r.message.value).sum();
        let receipts_count: u64 = receipts.len() as u64;

        match aggregator::check_and_aggregate_receipts(
            &self.domain_separator,
            receipts.as_slice(),
            previous_rav,
            &self.signers,
        ) {
            Ok(res) => {
                TOTAL_GRT_AGGREGATED.inc_by(receipts_grt as f64);
                TOTAL_AGGREGATED_RECEIPTS.inc_by(receipts_count);
                AGGREGATION_SUCCESS_COUNTER.inc();
                if let Some(kafka) = &self.kafka {
                    produce_kafka_records(
                        kafka,
                        &res.message.payer,
                        &res.message.collectionId,
                        res.message.valueAggregate,
                    );
                }

                let response = graph_tally::RavResponse {
                    rav: Some(res.into()),
                };
                Ok(Response::new(response))
            }
            Err(e) => {
                AGGREGATION_FAILURE_COUNTER.inc();
                Err(Status::failed_precondition(e.to_string()))
            }
        }
    }
}

pub async fn run_server(
    port: u16,
    signers: Arc<SignerRegistry>,
    domain_separator: Eip712Domain,
    max_request_body_size: u32,
    max_response_body_size: u32,
    request_timeout: Duration,
    kafka: Option<rdkafka::producer::ThreadedProducer<rdkafka::producer::DefaultProducerContext>>,
) -> Result<(JoinHandle<()>, std::net::SocketAddr)> {
    let rpc_impl = RpcImpl {
        signers,
        domain_separator,
        kafka,
    };
    let grpc_service =
        create_grpc_service(rpc_impl, max_request_body_size, max_response_body_size)?;

    let service = Router::new()
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .merge(grpc_service.into_axum_router());

    // Create a `TcpListener` using tokio.
    let listener = TcpListener::bind(&format!("0.0.0.0:{port}"))
        .await
        .expect("Failed to bind to graph_tally_aggregator port");

    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, Shared::new(service))
            .with_graceful_shutdown(shutdown_handler())
            .await
        {
            log::error!("Graph Tally Aggregator error: {e}");
        }
    });

    Ok((handle, addr))
}

/// Graceful shutdown handler
async fn shutdown_handler() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    info!("Signal received, starting graceful shutdown");
}

fn create_grpc_service(
    rpc_impl: RpcImpl,
    max_request_body_size: u32,
    max_response_body_size: u32,
) -> Result<Routes> {
    // Register both the new GraphTallyAggregator and legacy TapAggregator services
    // The same implementation backs both services
    #[allow(deprecated)]
    let legacy_service = v2::tap_aggregator_server::TapAggregatorServer::new(rpc_impl.clone())
        .accept_compressed(CompressionEncoding::Zstd)
        .max_decoding_message_size(max_request_body_size as usize)
        .max_encoding_message_size(max_response_body_size as usize);

    let new_service =
        graph_tally::graph_tally_aggregator_server::GraphTallyAggregatorServer::new(rpc_impl)
            .accept_compressed(CompressionEncoding::Zstd)
            .max_decoding_message_size(max_request_body_size as usize)
            .max_encoding_message_size(max_response_body_size as usize);

    let grpc_service = Routes::new(legacy_service)
        .add_service(new_service)
        .prepare();

    Ok(grpc_service)
}

fn produce_kafka_records<K: Debug>(
    kafka: &rdkafka::producer::ThreadedProducer<rdkafka::producer::DefaultProducerContext>,
    sender: &Address,
    key_fragment: &K,
    aggregated_value: u128,
) {
    let topic = "gateway_ravs";
    let key = format!("{sender:?}:{key_fragment:?}");
    let payload = aggregated_value.to_string();
    let result = kafka.send(
        rdkafka::producer::BaseRecord::to(topic)
            .key(&key)
            .payload(&payload),
    );
    match result {
        Ok(_) => {
            KAFKA_PUBLISH_SUCCESS_COUNTER.inc();
        }
        Err((err, _)) => {
            KAFKA_PUBLISH_FAILURE_COUNTER.inc();
            error!(
                "Failed to publish RAV to Kafka topic {topic}: {err}. \
                 RAV was still returned to client - escrow tracking may drift."
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
mod tests {
    use std::{net::SocketAddr, str::FromStr, sync::Arc, time::Duration};

    use graph_tally_core::{graph_tally_eip712_domain, signed_message::Eip712SignedMessage};
    use graph_tally_graph::{Receipt, ReceiptAggregateVoucher};
    use prost::Message;
    use rstest::*;
    use thegraph_core::alloy::{
        dyn_abi::Eip712Domain,
        primitives::{Address, FixedBytes},
        signers::local::PrivateKeySigner,
    };
    use tonic::{transport::Channel, Code};

    use crate::{
        grpc::graph_tally::{
            graph_tally_aggregator_client::GraphTallyAggregatorClient, RavRequest,
        },
        server,
        signers::SignerRegistry,
    };

    #[derive(Clone)]
    struct Keys {
        wallet: PrivateKeySigner,
        address: Address,
    }

    fn keys() -> Keys {
        let wallet = PrivateKeySigner::random();
        let address = wallet.address();
        Keys { wallet, address }
    }

    async fn connect(addr: SocketAddr) -> GraphTallyAggregatorClient<Channel> {
        GraphTallyAggregatorClient::connect(format!("http://127.0.0.1:{}", addr.port()))
            .await
            .unwrap()
    }

    #[fixture]
    fn collection_id() -> FixedBytes<32> {
        FixedBytes::from([0xab; 32])
    }

    #[fixture]
    fn payer() -> Address {
        Address::from_str("0xabababababababababababababababababababab").unwrap()
    }

    #[fixture]
    fn data_service() -> Address {
        Address::from_str("0xdeaddeaddeaddeaddeaddeaddeaddeaddeaddead").unwrap()
    }

    #[fixture]
    fn service_provider() -> Address {
        Address::from_str("0xbeefbeefbeefbeefbeefbeefbeefbeefbeefbeef").unwrap()
    }

    #[fixture]
    fn domain_separator() -> Eip712Domain {
        graph_tally_eip712_domain(1, Address::from([0x11u8; 20]))
    }

    #[fixture]
    fn max_request_body_size() -> u32 {
        100 * 1024
    }

    #[fixture]
    fn max_response_body_size() -> u32 {
        100 * 1024
    }

    #[fixture]
    fn request_timeout() -> Duration {
        Duration::from_secs(60)
    }

    #[rstest]
    #[case::basic_rav_test (vec![45,56,34,23])]
    #[case::rav_from_zero_valued_receipts (vec![0,0,0,0])]
    #[tokio::test]
    async fn signed_rav_is_valid_with_no_previous_rav(
        domain_separator: Eip712Domain,
        max_request_body_size: u32,
        max_response_body_size: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
        #[case] values: Vec<u128>,
        #[values(0, 1, 2)] random_seed: u64,
    ) {
        // The keys that will be used to sign the new RAVs

        use rand::{rngs::StdRng, seq::IndexedRandom, SeedableRng};
        let keys_main = keys();
        // Extra keys to test the server's ability to accept multiple signers as input
        let keys_0 = keys();
        let keys_1 = keys();
        // Vector of all wallets to make it easier to select one randomly
        let all_wallets = [keys_main.clone(), keys_0.clone(), keys_1.clone()];
        // PRNG for selecting a random wallet
        let mut rng = StdRng::seed_from_u64(random_seed);

        // Start the server.
        let (handle, local_addr) = server::run_server(
            0,
            Arc::new(
                SignerRegistry::build(
                    [(payer, keys_main.wallet.clone())],
                    [(payer, keys_0.address), (payer, keys_1.address)],
                )
                .unwrap(),
            ),
            domain_separator.clone(),
            max_request_body_size,
            max_response_body_size,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        let mut client = connect(local_addr).await;

        // Create receipts
        let mut receipts = Vec::new();
        for value in values {
            receipts.push(
                Eip712SignedMessage::new(
                    &domain_separator,
                    Receipt::new(collection_id, payer, data_service, service_provider, value)
                        .unwrap(),
                    &all_wallets.choose(&mut rng).unwrap().wallet,
                )
                .unwrap(),
            );
        }

        // Skipping receipts validation in this test, aggregate_receipts assumes receipts are valid.
        // Create RAV through the server.
        let remote_rav = client
            .aggregate_receipts(RavRequest::new(receipts.clone(), None))
            .await
            .unwrap()
            .into_inner()
            .signed_rav()
            .unwrap();

        let local_rav = ReceiptAggregateVoucher::aggregate_receipts(
            collection_id,
            payer,
            data_service,
            service_provider,
            &receipts,
            None,
        )
        .unwrap();

        assert!(remote_rav.message.collectionId == local_rav.collectionId);
        assert!(remote_rav.message.timestampNs == local_rav.timestampNs);
        assert!(remote_rav.message.valueAggregate == local_rav.valueAggregate);

        assert!(remote_rav.recover_signer(&domain_separator).unwrap() == keys_main.address);

        handle.abort();
    }

    #[rstest]
    #[case::basic_rav_test (vec![45,56,34,23])]
    #[case::rav_from_zero_valued_receipts (vec![0,0,0,0])]
    #[tokio::test]
    async fn signed_rav_is_valid_with_previous_rav(
        domain_separator: Eip712Domain,
        max_request_body_size: u32,
        max_response_body_size: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
        #[case] values: Vec<u128>,
        #[values(0, 1, 2, 3, 4)] random_seed: u64,
    ) {
        // The keys that will be used to sign the new RAVs

        use rand::{rngs::StdRng, seq::IndexedRandom, SeedableRng};
        let keys_main = keys();
        // Extra keys to test the server's ability to accept multiple signers as input
        let keys_0 = keys();
        let keys_1 = keys();
        // Vector of all wallets to make it easier to select one randomly
        let all_wallets = [keys_main.clone(), keys_0.clone(), keys_1.clone()];
        // PRNG for selecting a random wallet
        let mut rng = StdRng::seed_from_u64(random_seed);

        // Start the server.
        let (handle, local_addr) = server::run_server(
            0,
            Arc::new(
                SignerRegistry::build(
                    [(payer, keys_main.wallet.clone())],
                    [(payer, keys_0.address), (payer, keys_1.address)],
                )
                .unwrap(),
            ),
            domain_separator.clone(),
            max_request_body_size,
            max_response_body_size,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        let mut client = connect(local_addr).await;

        // Create receipts
        let mut receipts = Vec::new();
        for value in values {
            receipts.push(
                Eip712SignedMessage::new(
                    &domain_separator,
                    Receipt::new(collection_id, payer, data_service, service_provider, value)
                        .unwrap(),
                    &all_wallets.choose(&mut rng).unwrap().wallet,
                )
                .unwrap(),
            );
        }

        // Create previous RAV from first half of receipts locally
        let prev_rav = ReceiptAggregateVoucher::aggregate_receipts(
            collection_id,
            payer,
            data_service,
            service_provider,
            &receipts[0..receipts.len() / 2],
            None,
        )
        .unwrap();
        let signed_prev_rav = Eip712SignedMessage::new(
            &domain_separator,
            prev_rav,
            &all_wallets.choose(&mut rng).unwrap().wallet,
        )
        .unwrap();

        // Create new RAV from last half of receipts and prev_rav through the server
        let rav = client
            .aggregate_receipts(RavRequest::new(
                receipts[receipts.len() / 2..receipts.len()].to_vec(),
                Some(signed_prev_rav),
            ))
            .await
            .unwrap()
            .into_inner()
            .signed_rav()
            .unwrap();

        assert!(rav.recover_signer(&domain_separator).unwrap() == keys_main.address);

        handle.abort();
    }

    /// Test that the server rejects a request whose message exceeds the configured request
    /// body size, and accepts one that fits exactly.
    #[rstest]
    #[tokio::test]
    async fn request_size_limit(
        domain_separator: Eip712Domain,
        max_response_body_size: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
    ) {
        // The keys that will be used to sign the new RAVs
        let keys_main = keys();

        // Create receipts
        let mut receipts = Vec::new();
        for _ in 0..200 {
            receipts.push(
                Eip712SignedMessage::new(
                    &domain_separator,
                    Receipt::new(
                        collection_id,
                        payer,
                        data_service,
                        service_provider,
                        u128::MAX / 1000,
                    )
                    .unwrap(),
                    &keys_main.wallet,
                )
                .unwrap(),
            );
        }

        // Size the limit to the encoded request minus its last receipt, so that request fits
        // exactly and the full one is over by one receipt.
        let fits = RavRequest::new(receipts[..receipts.len() - 1].to_vec(), None);
        let too_large = RavRequest::new(receipts, None);
        let max_request_body_size = fits.encoded_len() as u32;

        // Start the server.
        let (handle, local_addr) = server::run_server(
            0,
            Arc::new(SignerRegistry::build([(payer, keys_main.wallet.clone())], []).unwrap()),
            domain_separator.clone(),
            max_request_body_size,
            max_response_body_size,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        let mut client = connect(local_addr).await;

        // Skipping receipts validation in this test, aggregate_receipts assumes receipts are valid.
        let res = client.aggregate_receipts(fits).await;
        assert!(res.is_ok(), "{res:?}");

        let status = client.aggregate_receipts(too_large).await.unwrap_err();
        assert_eq!(status.code(), Code::OutOfRange, "{status:?}");

        handle.abort();
    }
}
