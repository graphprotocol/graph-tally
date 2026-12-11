# Graph Tally Aggregator

A stateless gRPC service that lets clients request an aggregate receipt from a list of individual receipts.

Graph Tally Aggregator is run by [gateway](https://github.com/edgeandnode/gateway/blob/main/README.md)
operators.

As described in the [gateway README section on Graph Tally](https://github.com/edgeandnode/gateway/blob/main/README.md#tap):

> The `gateway` acts as a Graph Tally sender, where each indexer request is sent with a receipt. The `gateway` operator is expected to run 2 additional services:
>
> - `graph_tally_aggregator` (this crate!): public endpoint where indexers can aggregate receipts into RAVs
> - [tap-escrow-manager](https://github.com/edgeandnode/tap-escrow-manager): maintains escrow balances for the sender. This service requires data exported by the gateway into the "indexer requests" topic to calculate the value of outstanding receipts to each indexer.
>
> The `gateway` operator is also expected to manage at least 2 wallets:
>
> - sender: requires ETH for transaction gas and GRT to allocate into escrow balances for paying indexers
> - authorized signer: used by the `gateway` and `graph_tally_aggregator` to sign receipts and RAVs

## Settings

```txt
A gRPC service for Graph Tally that lets clients request an aggregate receipt from a list of
individual receipts.

Usage: graph_tally_aggregator [OPTIONS]

Options:
      --port <PORT>
          Port to listen on for gRPC requests [env: GRAPH_TALLY_PORT=] [default: 8080]
      --signers <SIGNERS>
          Signing key per payer, as `;`-separated `<payer>=<signer private key>` entries
          [env: GRAPH_TALLY_SIGNERS=]
      --accepted-signers <ACCEPTED_SIGNERS>
          Extra accepted receipt signers per payer, as `;`-separated `<payer>=<signer>` entries
          [env: GRAPH_TALLY_ACCEPTED_SIGNERS=]
      --max-request-body-size <MAX_REQUEST_BODY_SIZE>
          Maximum size of a decoded gRPC request message in bytes. Defaults to 4MiB, tonic's own default [env: GRAPH_TALLY_MAX_REQUEST_BODY_SIZE=] [default: 4194304]
      --max-response-body-size <MAX_RESPONSE_BODY_SIZE>
          Maximum size of an encoded gRPC response message in bytes. Defaults to 100kB [env: GRAPH_TALLY_MAX_RESPONSE_BODY_SIZE=] [default: 102400]
      --request-timeout-secs <REQUEST_TIMEOUT_SECS>
          Maximum time in seconds allowed for processing a request. This timeout protects against
          Slowloris-style DoS attacks by ensuring that connections cannot be held open indefinitely.
          Defaults to 60 seconds [env: GRAPH_TALLY_REQUEST_TIMEOUT_SECS=] [default: 60]
      --metrics-port <METRICS_PORT>
          Metrics server port [env: GRAPH_TALLY_METRICS_PORT=] [default: 5000]
      --domain-chain-id <DOMAIN_CHAIN_ID>
          Domain chain ID for EIP-712 domain separator [env: GRAPH_TALLY_DOMAIN_CHAIN_ID=]
      --domain-verifying-contract <DOMAIN_VERIFYING_CONTRACT>
          Domain verifying contract for EIP-712 domain separator [env: GRAPH_TALLY_DOMAIN_VERIFYING_CONTRACT=]
      --kafka-config <KAFKA_CONFIG>
          Kafka configuration [env: GRAPH_TALLY_KAFKA_CONFIG=]
  -h, --help
          Print help
  -V, --version
          Print version
```

## Signing keys and payers

A RAV carries the `payer` named in the receipts it aggregates, and `GraphTallyCollector` recovers the
RAV's signer and requires it to be authorized for **that** payer. A RAV signed by a key belonging to a
different payer is rejected by indexers and uncollectable on chain.

Because the collector binds each signer to exactly one authorizer, one key cannot serve two payers.
Serving more than one payer therefore takes one signing key per payer:

```sh
GRAPH_TALLY_SIGNERS="0xPAYER_A=0xSIGNER_KEY_A;0xPAYER_B=0xSIGNER_KEY_B"
```

Left of `=` is a payer **address**; right of `=` is the private key of a **signer** authorized on chain
for that payer. It is not the payer's own key -- that controls the escrow balance and belongs with the
escrow manager, not with a public-facing service.

The aggregator picks the signing key from the payer on the incoming receipts, and refuses requests for
a payer it holds no key for rather than signing with whatever key is at hand.

### Rotating a signer within one payer

Receipts already issued under the previous signer stay valid as long as that address remains accepted
**for its own payer**. List it explicitly, repeating the payer for several:

```sh
GRAPH_TALLY_ACCEPTED_SIGNERS="0xPAYER_A=0xOLD_SIGNER_A;0xPAYER_A=0xOLDER_SIGNER_A"
```

Each payer's own signing address is always accepted, so it need not be listed. Accepted signers are
scoped per payer: a signer accepted for payer A does not vouch for payer B's receipts.

The old signer must also stay authorized on chain until the last RAV it signed has been collected.
Revocation is `thawSigner` → wait out `REVOKE_AUTHORIZATION_THAWING_PERIOD` → `revokeAuthorizedSigner`.

### Migrating to a new payer

A payer change is not a signer rotation. Keep a `GRAPH_TALLY_SIGNERS` entry for the old payer, with a
key authorized to *it*, until every receipt issued under that payer has been aggregated and collected.
Dropping the old entry early leaves those receipts unaggregatable.

### Single-payer deployments

Use `GRAPH_TALLY_SIGNERS` with one entry. There is no separate single-payer mode: naming the payer is
what lets receipts for any *other* payer be refused, and a key on its own cannot say which payer it
belongs to.

`GRAPH_TALLY_PRIVATE_KEY` and `GRAPH_TALLY_PUBLIC_KEYS` were removed. Nothing reads them any more, so
a deployment that still sets them starts normally and ignores them -- remove them from the manifest
rather than relying on an error. Startup fails only if `GRAPH_TALLY_SIGNERS` is unset.

To find the payer for an existing key, read the `authorizer` field of
`GraphTallyCollector.authorizations(<that key's address>)`, or take it from the escrow manager's
`payer = 0x…` startup line.

Please refer to [GraphTallyCollector](https://github.com/graphprotocol/contracts/blob/main/packages/horizon/contracts/payments/collectors/GraphTallyCollector.sol) for more information about Receipt Aggregate Voucher signing keys.

## Operational recommendations

This is just meant to be a non-exhaustive list of reminders for safely operating the Graph Tally Aggregator. It being an HTTP
service, use your best judgement and apply the industry-standard best practices when serving HTTP to the public
internet.

- Advertise through a safe DNS service (w/ DNSSEC, etc)
- Expose through HTTPS only (by reverse-proxying)
- Use a WAF, to leverage (if available):
  - DDoS protection, rate limiting, etc.
  - Geofencing, depending on the operator's jurisdiction.
  - HTTP response inspection.

The aggregator applies no connection limit of its own, so enforce one at the reverse proxy.
`GRAPH_TALLY_MAX_CONNECTIONS` was removed: it limited JSON-RPC connections and never applied to gRPC
requests. A deployment that still sets it as an environment variable starts normally and ignores it --
remove it from the manifest. Passing `--max-connections` on the command line is now a startup error.

The service speaks gRPC over HTTP/2, so a reverse proxy in front of it must forward HTTP/2 (`h2c` to the
backend). Clients should send requests zstd-compressed, as RAV requests can be quite large.

## gRPC API

The aggregator serves two gRPC services on the same port. Both have one method, `AggregateReceipts`,
take the same messages, and run the same aggregation:

| Service | Proto | Status |
| ------- | ----- | ------ |
| `graph_tally.GraphTallyAggregator` | [`proto/graph_tally.proto`](proto/graph_tally.proto) | Current. New clients should use this. |
| `tap_aggregator.v2.TapAggregator` | [`proto/tap_aggregator_legacy.proto`](proto/tap_aggregator_legacy.proto) | Deprecated. Kept for existing tap-agents and will be removed. |

Both services accept zstd-compressed requests. Rust clients can use the generated clients and the
conversions to and from `graph_tally_graph` types in this crate's `grpc` module.

### `AggregateReceipts(RavRequest) returns (RavResponse)`

Aggregates the given receipts, together with the optional `previous_rav`, into a new signed receipt
aggregate voucher. The RAV is signed with the key configured for the payer named in the receipts.

With the default 4MiB `--max-request-body-size`, a request fits at least 15,000 receipts (a receipt
encodes to about 220 bytes). If you have more receipts to aggregate, call `AggregateReceipts` multiple
times, passing the previous RAV each time.

**Receipt Structure:**

- `collection_id`: 32-byte identifier for the collection
- `payer`: Address of the payer
- `data_service`: Address of the data service
- `service_provider`: Address of the service provider
- `timestamp_ns`: Timestamp in nanoseconds
- `nonce`: Unique nonce
- `value`: Receipt value

**RAV Structure:**

- `collection_id`: Collection identifier
- `payer`: Payer address
- `data_service`: Data service address
- `service_provider`: Service provider address
- `timestamp_ns`: Latest timestamp
- `value_aggregate`: Total aggregated value
- `metadata`: Additional metadata (bytes)

Values are `Uint128` messages split into `high` and `low` 64-bit halves. Signatures are 65-byte
`r || s || v` byte strings.

**Errors:**

| Code | Meaning |
| ---- | ------- |
| `INVALID_ARGUMENT` | A receipt or the previous RAV could not be decoded (for example, a malformed address or signature). |
| `FAILED_PRECONDITION` | Aggregation failed: an empty batch, a signature from a signer not accepted for that payer, a payer this aggregator holds no key for, mixed collections, duplicate signatures, or a receipt not newer than the previous RAV. The message says which. |
| `OUT_OF_RANGE` | The request is larger than `--max-request-body-size`. |

## Metrics

The aggregator exposes Prometheus metrics for monitoring. Key metrics include:

| Metric | Type | Description |
|--------|------|-------------|
| `aggregation_success_count` | Counter | Number of successful receipt aggregation requests |
| `aggregation_failure_count` | Counter | Number of failed receipt aggregation requests |
| `total_aggregated_receipts` | Counter | Total number of receipts successfully aggregated |
| `total_aggregated_grt` | Counter | Total successfully aggregated GRT value (wei) |
| `kafka_publish_success_total` | Counter | Number of successful Kafka publish attempts for RAV records |
| `kafka_publish_failure_total` | Counter | Number of failed Kafka publish attempts for RAV records |

### Kafka Failure Handling

When Kafka publishing fails, the aggregator:
- Increments `kafka_publish_failure_total`
- Logs an error with context about potential escrow tracking drift
- **Still returns the RAV to the client** (availability over consistency)

Operators should alert on `kafka_publish_failure_total > 0` to detect Kafka connectivity issues. If Kafka messages are lost, `tap-escrow-manager` may underestimate debt—see the `debts` config override in tap-escrow-manager for manual recovery.
