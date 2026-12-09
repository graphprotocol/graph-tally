use std::{
    fmt::Debug,
    panic::{self, AssertUnwindSafe},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use axum::{
    error_handling::{HandleError, HandleErrorLayer},
    extract::State,
    middleware::{self, Next},
    response::{IntoResponse, Response as HttpResponse},
    routing::post_service,
    BoxError, Router,
};
use graph_tally_core::signed_message::Eip712SignedMessage;
use graph_tally_graph::{Receipt, ReceiptAggregateVoucher};
use hyper::StatusCode;
use jsonrpsee::{
    core::async_trait,
    proc_macros::rpc,
    server::{ServerBuilder, ServerConfig, ServerHandle, TowerService},
};
use lazy_static::lazy_static;
use log::{error, info};
use prometheus::{
    exponential_buckets, register_counter, register_histogram, register_int_counter,
    register_int_gauge, Counter, Histogram, IntCounter, IntGauge,
};
use thegraph_core::alloy::{dyn_abi::Eip712Domain, primitives::Address};
use tokio::{net::TcpListener, signal, sync::oneshot, task::JoinHandle};
use tonic::{codec::CompressionEncoding, service::Routes, Request, Response, Status};
use tower::{layer::util::Identity, make::Shared, ServiceBuilder};

#[allow(deprecated)]
use crate::grpc::v2;
use crate::{
    aggregator,
    api_versioning::{
        graph_tally_rpc_api_versions_info, GraphTallyRpcApiVersion, GraphTallyRpcApiVersionsInfo,
        GRAPH_TALLY_RPC_API_VERSIONS_DEPRECATED,
    },
    error_codes::{JsonRpcErrorCode, JsonRpcWarningCode},
    grpc::graph_tally,
    jsonrpsee_helpers::{JsonRpcError, JsonRpcResponse, JsonRpcResult, JsonRpcWarning},
    signers::SignerRegistry,
    slots::Slots,
};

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
    static ref DEPRECATION_WARNING_COUNT: IntCounter = register_int_counter!(
        "deprecation_warning_count",
        "Number of deprecation warnings sent to clients."
    )
    .unwrap();
    static ref VERSION_ERROR_COUNT: IntCounter = register_int_counter!(
        "version_error_count",
        "Number of API version errors sent to clients."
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
    static ref REQUEST_REFUSED_COUNTER: IntCounter = register_int_counter!(
        "request_refused_count",
        "Number of requests refused because the verification queue was full."
    )
    .unwrap();
    static ref REQUEST_TIMEOUT_COUNTER: IntCounter = register_int_counter!(
        "request_timeout_count",
        "Number of requests that exceeded the request timeout."
    )
    .unwrap();
    static ref AGGREGATION_CANCELLED_COUNTER: IntCounter = register_int_counter!(
        "aggregation_cancelled_count",
        "Number of aggregation requests dropped (client cancel or timeout) before their \
         verification finished."
    )
    .unwrap();
    static ref AGGREGATION_QUEUE_DEPTH: IntGauge = register_int_gauge!(
        "aggregation_queue_depth",
        "Number of aggregation requests waiting for verification."
    )
    .unwrap();
    static ref AGGREGATION_QUEUE_WAIT: Histogram = register_histogram!(
        "aggregation_queue_wait_seconds",
        "Time aggregation requests waited for verification, including those dropped while \
         waiting.",
        exponential_buckets(0.001, 2.0, 17).unwrap()
    )
    .unwrap();
    static ref AGGREGATION_VERIFICATION_TIME: Histogram = register_histogram!(
        "aggregation_verification_seconds",
        "Time spent verifying and aggregating the receipts of one request.",
        exponential_buckets(0.001, 2.0, 15).unwrap()
    )
    .unwrap();
}

/// Generates the `RpcServer` trait that is used to define the JSON-RPC API.
///
/// Note that because of the way the `rpc` macro works, we cannot document the RpcServer trait here.
/// (So even this very docstring will not appear in the generated documentation...)
/// As a result, we document the JSON-RPC API in the `graph_tally_aggregator/README.md` file.
/// Do not forget to update the documentation there if you make any changes to the JSON-RPC API.
#[rpc(server)]
pub trait Rpc {
    /// Returns the versions of the Graph Tally JSON-RPC API implemented by this server.
    #[method(name = "api_versions")]
    fn api_versions(&self) -> JsonRpcResult<GraphTallyRpcApiVersionsInfo>;

    /// Returns the EIP-712 domain separator information used by this server.
    /// The client is able to verify the signatures of the receipts and receipt aggregate vouchers.
    #[method(name = "eip712domain_info")]
    fn eip712_domain_info(&self) -> JsonRpcResult<Eip712Domain>;

    /// Aggregates the given receipts into a receipt aggregate voucher.
    /// Returns an error if the user expected API version is not supported.
    #[method(name = "aggregate_receipts")]
    async fn aggregate_receipts(
        &self,
        api_version: String,
        receipts: Vec<Eip712SignedMessage<Receipt>>,
        previous_rav: Option<Eip712SignedMessage<ReceiptAggregateVoucher>>,
    ) -> JsonRpcResult<Eip712SignedMessage<ReceiptAggregateVoucher>>;
}

#[derive(Clone)]
struct RpcImpl {
    // Shared rather than cloned per request: it holds private keys, and cloning them into
    // every connection handler serves no purpose.
    signers: Arc<SignerRegistry>,
    domain_separator: Eip712Domain,
    kafka: Option<rdkafka::producer::ThreadedProducer<rdkafka::producer::DefaultProducerContext>>,
    /// One verification at a time, with a bounded queue; see [`RpcImpl::verify`].
    verification: Arc<Slots>,
}

impl RpcImpl {
    /// Checks and aggregates `receipts`; see [`RpcImpl::verify`].
    async fn aggregate(
        &self,
        receipts: Vec<Eip712SignedMessage<Receipt>>,
        previous_rav: Option<Eip712SignedMessage<ReceiptAggregateVoucher>>,
    ) -> Result<Eip712SignedMessage<ReceiptAggregateVoucher>> {
        let (signers, domain_separator) = (self.signers.clone(), self.domain_separator.clone());
        self.verify(move |is_cancelled| {
            aggregator::check_and_aggregate_receipts(
                &domain_separator,
                &receipts,
                previous_rav,
                &signers,
                is_cancelled,
            )
        })
        .await?
    }

    /// Runs `job` on the rayon pool once it is this request's turn; see [`on_rayon`].
    ///
    /// One request at a time, on the whole pool, so each finishes as soon as it can. Handed
    /// several, rayon interleaves them (a thread waiting on part of one starts another), and they
    /// all finish late together, past their clients' deadlines. The rest wait here, newest first
    /// (see [`Slots`]), where a request that is dropped costs nothing.
    async fn verify<T: Send + 'static>(
        &self,
        job: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> T + Send + 'static,
    ) -> Result<T> {
        let mut dropped = OnDrop::new(|| AGGREGATION_CANCELLED_COUNTER.inc());
        let slot = {
            let queued = Instant::now();
            AGGREGATION_QUEUE_DEPTH.inc();
            let _left_queue = OnDrop::new(move || {
                AGGREGATION_QUEUE_DEPTH.dec();
                AGGREGATION_QUEUE_WAIT.observe(queued.elapsed().as_secs_f64());
            });
            self.verification.acquire().await
        };
        let Some(_slot) = slot else {
            dropped.disarm();
            REQUEST_REFUSED_COUNTER.inc();
            return Err(Refused.into());
        };
        let started = Instant::now();
        let value = on_rayon(job).await;
        AGGREGATION_VERIFICATION_TIME.observe(started.elapsed().as_secs_f64());
        dropped.disarm();
        Ok(value)
    }
}

/// Runs a closure when dropped, unless disarmed.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    fn new(f: F) -> Self {
        Self(Some(f))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// The request was refused a place in the verification queue: see [`Slots`].
#[derive(Debug)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("aggregator verification queue full, retry later")
    }
}

impl std::error::Error for Refused {}

/// Runs CPU-bound `job` on the rayon pool and awaits its result.
///
/// Signature recovery takes seconds for a large batch. Run inline, it holds a tokio worker for
/// that long, and with few workers the runtime stops accepting streams and serving `/metrics`.
///
/// `job` gets a probe that turns true once the returned future is dropped, as it is when the
/// client resets the stream or the request times out, so abandoned work can stop early.
async fn on_rayon<T: Send + 'static>(
    job: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> T + Send + 'static,
) -> T {
    let (tx, rx) = oneshot::channel();
    rayon::spawn(move || {
        // Caught here and resumed on the caller's task, as if `job` had run inline: an
        // uncaught panic on a rayon thread aborts the process.
        let result = panic::catch_unwind(AssertUnwindSafe(|| job(&|| tx.is_closed())));
        let _ = tx.send(result);
    });
    match rx.await.expect("the rayon job always sends its result") {
        Ok(value) => value,
        Err(panic) => panic::resume_unwind(panic),
    }
}

/// Helper method that checks if the given API version is supported.
/// Returns an error if the API version is not supported.
fn parse_api_version(api_version: &str) -> Result<GraphTallyRpcApiVersion, JsonRpcError> {
    GraphTallyRpcApiVersion::from_str(api_version).map_err(|_| {
        jsonrpsee::types::ErrorObject::owned(
            JsonRpcErrorCode::InvalidVersion as i32,
            format!("Unsupported API version: \"{api_version}\"."),
            Some(graph_tally_rpc_api_versions_info()),
        )
    })
}

/// Helper method that checks if the given API version has a deprecation warning.
/// Returns a warning if the API version is deprecated.
fn check_api_version_deprecation(api_version: &GraphTallyRpcApiVersion) -> Option<JsonRpcWarning> {
    if GRAPH_TALLY_RPC_API_VERSIONS_DEPRECATED.contains(api_version) {
        Some(JsonRpcWarning::new(
            JsonRpcWarningCode::DeprecatedVersion as i32,
            format!(
                "The API version {api_version} will be deprecated. \
                Please check https://github.com/graphprotocol/timeline_aggregation_protocol for more information."
            ),
            Some(graph_tally_rpc_api_versions_info()),
        ))
    } else {
        None
    }
}

async fn aggregate_receipts_(
    rpc: &RpcImpl,
    api_version: String,
    receipts: Vec<Eip712SignedMessage<Receipt>>,
    previous_rav: Option<Eip712SignedMessage<ReceiptAggregateVoucher>>,
) -> JsonRpcResult<Eip712SignedMessage<ReceiptAggregateVoucher>> {
    // Return an error if the API version is not supported.
    let api_version = match parse_api_version(api_version.as_str()) {
        Ok(v) => v,
        Err(e) => {
            VERSION_ERROR_COUNT.inc();
            return Err(e);
        }
    };

    // Add a warning if the API version is to be deprecated.
    let mut warnings: Vec<JsonRpcWarning> = Vec::new();
    if let Some(w) = check_api_version_deprecation(&api_version) {
        warnings.push(w);
        DEPRECATION_WARNING_COUNT.inc();
    }

    // Validate receipt batch is not empty
    if receipts.is_empty() {
        return Err(jsonrpsee::types::ErrorObject::owned(
            JsonRpcErrorCode::Aggregation as i32,
            "Cannot aggregate empty receipt batch".to_string(),
            None::<()>,
        ));
    }

    log::debug!("Processing receipts");

    // Execute aggregation
    let res = rpc.aggregate(receipts, previous_rav).await;

    // Handle aggregation error
    match res {
        Ok(res) => Ok(JsonRpcResponse::warn(res, warnings)),
        Err(e) if e.is::<Refused>() => Err(jsonrpsee::types::ErrorObject::owned(
            JsonRpcErrorCode::Generic as i32,
            e.to_string(),
            None::<()>,
        )),
        Err(e) => Err(jsonrpsee::types::ErrorObject::owned(
            JsonRpcErrorCode::Aggregation as i32,
            e.to_string(),
            None::<()>,
        )),
    }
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

        match self.aggregate(receipts, previous_rav).await {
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
            Err(e) if e.is::<Refused>() => Err(Status::unavailable(e.to_string())),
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

        match self.aggregate(receipts, previous_rav).await {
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
            Err(e) if e.is::<Refused>() => Err(Status::unavailable(e.to_string())),
            Err(e) => {
                AGGREGATION_FAILURE_COUNTER.inc();
                Err(Status::failed_precondition(e.to_string()))
            }
        }
    }
}

#[async_trait]
impl RpcServer for RpcImpl {
    fn api_versions(&self) -> JsonRpcResult<GraphTallyRpcApiVersionsInfo> {
        Ok(JsonRpcResponse::ok(graph_tally_rpc_api_versions_info()))
    }

    fn eip712_domain_info(&self) -> JsonRpcResult<Eip712Domain> {
        Ok(JsonRpcResponse::ok(self.domain_separator.clone()))
    }

    async fn aggregate_receipts(
        &self,
        api_version: String,
        receipts: Vec<Eip712SignedMessage<Receipt>>,
        previous_rav: Option<Eip712SignedMessage<ReceiptAggregateVoucher>>,
    ) -> JsonRpcResult<Eip712SignedMessage<ReceiptAggregateVoucher>> {
        // Values for Prometheus metrics
        let receipts_grt: u128 = receipts.iter().map(|r| r.message.value).sum();
        let receipts_count: u64 = receipts.len() as u64;

        match aggregate_receipts_(self, api_version, receipts, previous_rav).await {
            Ok(res) => {
                TOTAL_GRT_AGGREGATED.inc_by(receipts_grt as f64);
                TOTAL_AGGREGATED_RECEIPTS.inc_by(receipts_count);
                AGGREGATION_SUCCESS_COUNTER.inc();
                if let Some(kafka) = &self.kafka {
                    produce_kafka_records(
                        kafka,
                        &res.data.message.payer,
                        &res.data.message.collectionId,
                        res.data.message.valueAggregate,
                    );
                }
                Ok(res)
            }
            // A refusal is counted as such, not as a failed aggregation.
            Err(e) if e.code() == JsonRpcErrorCode::Generic as i32 => Err(e),
            Err(e) => {
                AGGREGATION_FAILURE_COUNTER.inc();
                Err(e)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_server(
    port: u16,
    signers: Arc<SignerRegistry>,
    domain_separator: Eip712Domain,
    max_request_body_size: u32,
    max_response_body_size: u32,
    max_concurrent_connections: u32,
    max_pending_verifications: usize,
    request_timeout: Duration,
    kafka: Option<rdkafka::producer::ThreadedProducer<rdkafka::producer::DefaultProducerContext>>,
) -> Result<(JoinHandle<()>, std::net::SocketAddr)> {
    // Setting up the JSON RPC server
    let rpc_impl = RpcImpl {
        signers,
        domain_separator,
        kafka,
        verification: Slots::new(1, max_pending_verifications),
    };
    let (json_rpc_service, _) = create_json_rpc_service(
        rpc_impl.clone(),
        max_request_body_size,
        max_response_body_size,
        max_concurrent_connections,
    )?;

    async fn handle_anyhow_error(err: BoxError) -> (StatusCode, String) {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Something went wrong: {err}"),
        )
    }
    let json_rpc_router = Router::new()
        .route_service(
            "/",
            HandleError::new(post_service(json_rpc_service), handle_anyhow_error),
        )
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(json_rpc_timeout))
                .timeout(request_timeout),
        );

    let verification = rpc_impl.verification.clone();
    let grpc_service = create_grpc_service(rpc_impl)?;

    // `layer` wraps only the routes already present, and wraps each of them separately, so it
    // comes after the gRPC routes and the limit is global: one semaphore for every route.
    // Layered after the gRPC routes are in place: axum's `layer` wraps only existing routes.
    let grpc_router = grpc_service.into_axum_router().layer(
        ServiceBuilder::new()
            .layer(HandleErrorLayer::new(grpc_timeout_status))
            .timeout(request_timeout)
            .layer(middleware::from_fn_with_state(
                verification,
                refuse_while_full,
            )),
    );

    let service = tower::steer::Steer::new(
        [json_rpc_router, grpc_router],
        |req: &hyper::Request<_>, _services: &[_]| {
            if req
                .headers()
                .get(hyper::header::CONTENT_TYPE)
                .map(|content_type| content_type.as_bytes())
                .filter(|content_type| content_type.starts_with(b"application/grpc"))
                .is_some()
            {
                // route to the gRPC service (second service element) when the
                // header is set
                1
            } else {
                // otherwise route to the REST service
                0
            }
        },
    );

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

/// Refuses a gRPC request before its body is read while the verification queue is full. Admitted,
/// it would upload its body only to evict the oldest waiting request, and under a retry storm
/// those uploads cost the CPU that verification needs. Requests still uploading do not count
/// towards the queue, so slow uploads cannot hold it full.
async fn refuse_while_full(
    State(verification): State<Arc<Slots>>,
    request: axum::extract::Request,
    next: Next,
) -> HttpResponse {
    if verification.is_full() {
        REQUEST_REFUSED_COUNTER.inc();
        return Status::unavailable(Refused.to_string())
            .into_http::<axum::body::Body>()
            .into_response();
    }
    next.run(request).await
}

/// Answers a JSON-RPC request that exceeded the request timeout, the only error its timeout
/// layer returns.
async fn json_rpc_timeout(_: BoxError) -> StatusCode {
    REQUEST_TIMEOUT_COUNTER.inc();
    StatusCode::REQUEST_TIMEOUT
}

/// Answers a gRPC request that exceeded the request timeout, the only error its timeout layer
/// returns, with DEADLINE_EXCEEDED. As an HTTP error, clients would see UNKNOWN.
async fn grpc_timeout_status(_: BoxError) -> HttpResponse {
    REQUEST_TIMEOUT_COUNTER.inc();
    Status::deadline_exceeded("request exceeded the aggregator's request timeout")
        .into_http::<axum::body::Body>()
        .into_response()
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

fn create_grpc_service(rpc_impl: RpcImpl) -> Result<Routes> {
    // Register both the new GraphTallyAggregator and legacy TapAggregator services
    // The same implementation backs both services
    #[allow(deprecated)]
    let legacy_service = v2::tap_aggregator_server::TapAggregatorServer::new(rpc_impl.clone())
        .accept_compressed(CompressionEncoding::Zstd);

    let new_service =
        graph_tally::graph_tally_aggregator_server::GraphTallyAggregatorServer::new(rpc_impl)
            .accept_compressed(CompressionEncoding::Zstd);

    let grpc_service = Routes::new(legacy_service)
        .add_service(new_service)
        .prepare();

    Ok(grpc_service)
}

fn create_json_rpc_service(
    rpc_impl: RpcImpl,
    max_request_body_size: u32,
    max_response_body_size: u32,
    max_concurrent_connections: u32,
) -> Result<(TowerService<Identity, Identity>, ServerHandle)> {
    let config = ServerConfig::builder()
        .max_request_body_size(max_request_body_size)
        .max_response_body_size(max_response_body_size)
        .max_connections(max_concurrent_connections)
        .http_only()
        .build();

    let service_builder = ServerBuilder::new().set_config(config).to_service_builder();
    use jsonrpsee::server::stop_channel;
    let (stop_handle, server_handle) = stop_channel();
    let handle = service_builder.build(rpc_impl.into_rpc(), stop_handle);
    Ok((handle, server_handle))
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
    use std::{
        str::FromStr,
        sync::Arc,
        time::{Duration, Instant},
    };

    use graph_tally_core::{graph_tally_eip712_domain, signed_message::Eip712SignedMessage};
    use graph_tally_graph::{Receipt, ReceiptAggregateVoucher};
    use jsonrpsee::{core::client::ClientT, http_client::HttpClientBuilder, rpc_params};
    use rstest::*;
    use thegraph_core::alloy::{
        dyn_abi::Eip712Domain,
        primitives::{Address, FixedBytes},
        signers::local::PrivateKeySigner,
    };
    use tokio::task::JoinHandle;

    use crate::{
        grpc::graph_tally::{self, graph_tally_aggregator_server::GraphTallyAggregator},
        server,
        signers::SignerRegistry,
        slots::Slots,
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
    fn http_request_size_limit() -> u32 {
        100 * 1024
    }

    #[fixture]
    fn http_response_size_limit() -> u32 {
        100 * 1024
    }

    #[fixture]
    fn http_max_concurrent_connections() -> u32 {
        1
    }

    #[fixture]
    fn request_timeout() -> Duration {
        Duration::from_secs(60)
    }

    /// Dropping the future that awaits an offloaded job, as a client reset or a timeout does,
    /// tells the job to stop.
    #[tokio::test]
    async fn dropping_the_request_cancels_its_job() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let request = tokio::spawn(server::on_rayon(move |is_cancelled| {
            started_tx.send(()).unwrap();
            let give_up = Instant::now() + Duration::from_secs(10);
            while !is_cancelled() && Instant::now() < give_up {
                std::thread::yield_now();
            }
            seen_tx.send(is_cancelled()).unwrap();
        }));

        started_rx.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(
            seen_rx.await.unwrap(),
            "the job did not see its request dropped"
        );
    }

    fn rpc(max_waiting: usize) -> server::RpcImpl {
        server::RpcImpl {
            signers: Arc::new(SignerRegistry::build([(payer(), keys().wallet)], []).unwrap()),
            domain_separator: domain_separator(),
            kafka: None,
            verification: Slots::new(1, max_waiting),
        }
    }

    /// Takes the verification slot with a job that runs until `release` is sent.
    async fn hold(rpc: &server::RpcImpl) -> (std::sync::mpsc::Sender<()>, JoinHandle<()>) {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let rpc = rpc.clone();
        let job = tokio::spawn(async move {
            rpc.verify(move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .await
            .unwrap()
        });
        started_rx.await.unwrap();
        (release_tx, job)
    }

    /// One verification at a time, and the newest waiting request goes next.
    #[tokio::test]
    async fn verifies_one_request_at_a_time_newest_first() {
        let rpc = rpc(usize::MAX);
        let (release, first) = hold(&rpc).await;
        let (order_tx, mut order) = tokio::sync::mpsc::unbounded_channel();
        for (queued, name) in ["older", "newer"].into_iter().enumerate() {
            let (waiting, order_tx) = (rpc.clone(), order_tx.clone());
            tokio::spawn(async move { waiting.verify(move |_| order_tx.send(name)).await });
            let queues = async {
                while rpc.verification.waiting() <= queued {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), queues)
                .await
                .expect("did not queue behind the first");
        }

        let early = tokio::time::timeout(Duration::from_millis(200), order.recv()).await;
        assert!(early.is_err(), "{early:?} verified alongside the first");
        release.send(()).unwrap();
        first.await.unwrap();
        assert_eq!(order.recv().await, Some("newer"));
        assert_eq!(order.recv().await, Some("older"));
    }

    /// A request refused a place in the queue gets UNAVAILABLE, not a failed aggregation.
    #[tokio::test]
    async fn a_refused_request_gets_unavailable() {
        let rpc = rpc(0);
        let (release, first) = hold(&rpc).await;

        let status = GraphTallyAggregator::aggregate_receipts(
            &rpc,
            tonic::Request::new(graph_tally::RavRequest::new(vec![], None)),
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unavailable);

        release.send(()).unwrap();
        first.await.unwrap();
    }

    /// A panic in an offloaded job reaches the request, as it would inline, instead of
    /// aborting the process from a rayon thread.
    #[tokio::test]
    async fn offloaded_panic_reaches_the_request() {
        let err = tokio::spawn(server::on_rayon(|_| panic!("job panicked")))
            .await
            .unwrap_err();
        assert!(err.is_panic());
    }

    #[rstest]
    #[tokio::test]
    async fn protocol_version(
        payer: Address,
        domain_separator: Eip712Domain,
        http_request_size_limit: u32,
        http_response_size_limit: u32,
        http_max_concurrent_connections: u32,
        request_timeout: Duration,
    ) {
        // The keys that will be used to sign the new RAVs
        let keys_main = keys();

        // Start the JSON-RPC server.
        let (handle, local_addr) = server::run_server(
            0,
            Arc::new(SignerRegistry::build([(payer, keys_main.wallet.clone())], []).unwrap()),
            domain_separator,
            http_request_size_limit,
            http_response_size_limit,
            http_max_concurrent_connections,
            64,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        // Start the JSON-RPC client.
        let client = HttpClientBuilder::default()
            .build(format!("http://127.0.0.1:{}", local_addr.port()))
            .unwrap();
        let _: server::JsonRpcResponse<server::GraphTallyRpcApiVersionsInfo> = client
            .request("api_versions", rpc_params!(None::<()>))
            .await
            .unwrap();

        handle.abort();
    }

    #[rstest]
    #[case::basic_rav_test (vec![45,56,34,23])]
    #[case::rav_from_zero_valued_receipts (vec![0,0,0,0])]
    #[tokio::test]
    async fn signed_rav_is_valid_with_no_previous_rav(
        domain_separator: Eip712Domain,
        http_request_size_limit: u32,
        http_response_size_limit: u32,
        http_max_concurrent_connections: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
        #[case] values: Vec<u128>,
        #[values("0.0")] api_version: &str,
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

        // Start the JSON-RPC server.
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
            http_request_size_limit,
            http_response_size_limit,
            http_max_concurrent_connections,
            64,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        // Start the JSON-RPC client.
        let client = HttpClientBuilder::default()
            .build(format!("http://127.0.0.1:{}", local_addr.port()))
            .unwrap();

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
        // Create RAV through the JSON-RPC server.
        let res: server::JsonRpcResponse<Eip712SignedMessage<ReceiptAggregateVoucher>> = client
            .request(
                "aggregate_receipts",
                rpc_params!(api_version, &receipts, None::<()>),
            )
            .await
            .unwrap();

        let remote_rav = res.data;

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
        http_request_size_limit: u32,
        http_response_size_limit: u32,
        http_max_concurrent_connections: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
        #[case] values: Vec<u128>,
        #[values("0.0")] api_version: &str,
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

        // Start the JSON-RPC server.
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
            http_request_size_limit,
            http_response_size_limit,
            http_max_concurrent_connections,
            64,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        // Start the JSON-RPC client.
        let client = HttpClientBuilder::default()
            .build(format!("http://127.0.0.1:{}", local_addr.port()))
            .unwrap();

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

        // Create new RAV from last half of receipts and prev_rav through the JSON-RPC server
        let res: server::JsonRpcResponse<Eip712SignedMessage<ReceiptAggregateVoucher>> = client
            .request(
                "aggregate_receipts",
                rpc_params!(
                    api_version,
                    &receipts[receipts.len() / 2..receipts.len()],
                    Some(signed_prev_rav)
                ),
            )
            .await
            .unwrap();

        let rav = res.data;

        assert!(rav.recover_signer(&domain_separator).unwrap() == keys_main.address);

        handle.abort();
    }

    #[rstest]
    #[tokio::test]
    async fn invalid_api_version(
        domain_separator: Eip712Domain,
        http_request_size_limit: u32,
        http_response_size_limit: u32,
        http_max_concurrent_connections: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
    ) {
        // The keys that will be used to sign the new RAVs
        let keys_main = keys();

        // Start the JSON-RPC server.
        let (handle, local_addr) = server::run_server(
            0,
            Arc::new(SignerRegistry::build([(payer, keys_main.wallet.clone())], []).unwrap()),
            domain_separator.clone(),
            http_request_size_limit,
            http_response_size_limit,
            http_max_concurrent_connections,
            64,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        // Start the JSON-RPC client.
        let client = HttpClientBuilder::default()
            .build(format!("http://127.0.0.1:{}", local_addr.port()))
            .unwrap();

        // Create receipts
        let receipts = vec![Eip712SignedMessage::new(
            &domain_separator,
            Receipt::new(collection_id, payer, data_service, service_provider, 42).unwrap(),
            &keys_main.wallet,
        )
        .unwrap()];

        // Skipping receipts validation in this test, aggregate_receipts assumes receipts are valid.
        // Create RAV through the JSON-RPC server.
        let res: Result<
            server::JsonRpcResponse<Eip712SignedMessage<ReceiptAggregateVoucher>>,
            jsonrpsee::core::ClientError,
        > = client
            .request(
                "aggregate_receipts",
                rpc_params!("invalid version string", &receipts, None::<()>),
            )
            .await;

        assert!(res.is_err());

        // Make sure the JSON-RPC error is "invalid version"
        assert!(res
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Unsupported API version"));

        // Check the API versions returned by the server
        match res.expect_err("Expected an error") {
            jsonrpsee::core::ClientError::Call(err) => {
                let versions: server::GraphTallyRpcApiVersionsInfo =
                    serde_json::from_str(err.data().unwrap().get()).unwrap();
                assert!(versions
                    .versions_supported
                    .contains(&server::GraphTallyRpcApiVersion::V0_0));
            }
            _ => panic!("Expected data in error"),
        }

        handle.abort();
    }

    /// Test that the server returns an error when the request size exceeds the limit.
    /// The server should return HTTP 413 (Request Entity Too Large).
    /// In this test, the request size limit is set to 100 kB, and we are expecting
    /// that to fit about 250 receipts. We also test with 300 receipts, which should
    /// exceed the limit.
    /// We conclude that a limit of 10MB should fit about 25k receipts, and thus
    /// the Graph Tally spec will require that the aggregator supports up to 15k receipts
    /// per aggregation request as a safe limit.
    #[rstest]
    #[tokio::test]
    async fn request_size_limit(
        domain_separator: Eip712Domain,
        http_response_size_limit: u32,
        http_max_concurrent_connections: u32,
        request_timeout: Duration,
        collection_id: FixedBytes<32>,
        payer: Address,
        data_service: Address,
        service_provider: Address,
        #[values("0.0")] api_version: &str,
    ) {
        // The keys that will be used to sign the new RAVs
        let keys_main = keys();

        // Set the request byte size limit to a value that easily triggers the HTTP 413
        // error.
        let http_request_size_limit = 100 * 1024;

        // Number of receipts that is just above the number that would fit within the
        // request size limit. V2 receipts are larger than V1 (more fields), so this
        // value accounts for the larger receipt size.
        let number_of_receipts_to_exceed_limit = 210;

        // Start the JSON-RPC server.
        let (handle, local_addr) = server::run_server(
            0,
            Arc::new(SignerRegistry::build([(payer, keys_main.wallet.clone())], []).unwrap()),
            domain_separator.clone(),
            http_request_size_limit,
            http_response_size_limit,
            http_max_concurrent_connections,
            64,
            request_timeout,
            None,
        )
        .await
        .unwrap();

        // Start the JSON-RPC client.
        let client = HttpClientBuilder::default()
            .build(format!("http://127.0.0.1:{}", local_addr.port()))
            .unwrap();

        // Create receipts
        let mut receipts = Vec::new();
        for _ in 1..number_of_receipts_to_exceed_limit {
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

        // Skipping receipts validation in this test, aggregate_receipts assumes receipts are valid.
        // Create RAV through the JSON-RPC server.
        // Test with a number of receipts that stays within request size limit
        let res: Result<
            server::JsonRpcResponse<Eip712SignedMessage<ReceiptAggregateVoucher>>,
            jsonrpsee::core::ClientError,
        > = client
            .request(
                "aggregate_receipts",
                rpc_params!(
                    api_version,
                    &receipts[..number_of_receipts_to_exceed_limit - 50],
                    None::<()>
                ),
            )
            .await;
        assert!(res.is_ok());

        // Create RAV through the JSON-RPC server.
        // Test with all receipts to exceed request size limit
        let res: Result<
            server::JsonRpcResponse<Eip712SignedMessage<ReceiptAggregateVoucher>>,
            jsonrpsee::core::ClientError,
        > = client
            .request(
                "aggregate_receipts",
                rpc_params!(api_version, &receipts, None::<()>),
            )
            .await;

        assert!(res.is_err());
        // Make sure the error is a HTTP 413 Content Too Large
        assert!(res.unwrap_err().to_string().contains("413"));

        handle.abort();
    }
}
