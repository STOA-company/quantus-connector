# Partner sandbox onboarding

Start with the [conformance suite](../quantus-connector/tests/sandbox_conformance.rs).
It runs the NH, GRVT and Hyperliquid adapters against local HTTP servers with synthetic
credentials, fixed clocks and in-memory ledgers. Each server binds to an ephemeral port
on `127.0.0.1`. You need no venue account or running gateway.

## Run from the workspace root

Install the [pinned Rust toolchain](../rust-toolchain.toml) and cache the dependencies
in [Cargo.lock](../Cargo.lock) before going offline. The first test command exercises
all three partners. Use a filter to investigate a single adapter.

```sh
export ALLOW_REAL_ORDERS=false CARGO_NET_OFFLINE=true
cargo test -p quantus-connector --test sandbox_conformance --locked
cargo test -p quantus-connector --test sandbox_conformance --locked -- nh::
cargo test -p quantus-connector --test sandbox_conformance --locked -- grvt::
cargo test -p quantus-connector --test sandbox_conformance --locked -- hyperliquid::
cargo test --workspace --locked
```

Keep `ALLOW_REAL_ORDERS=false` throughout. Both terminal order gates deny dispatch
when the variable is absent or false. An omitted `dry_run` selects a preview.
The library's order clients have separate controls. Start with `Broker::read_only`
or the dedicated read client. Keep the default write locks in place.

Cargo offline mode controls dependency access. The test fixtures control HTTP destinations.
Only the local order fixtures enable the adapter paths needed to inspect submitted
requests. Keep those fixtures bound to loopback. For an additional network boundary,
run the suite in a network namespace with only the loopback interface enabled.

## Tier 1 — conformance suite

In the tables, `origin` is the local server's HTTP origin including its assigned port.
The last column describes optional external configuration for a separate read-only
integration. The suite never contacts these hosts.

| Adapter | Authentication | Offline configuration | External sandbox configuration |
| --- | --- | --- | --- |
| [NH](../quantus-connector/src/adapters/nh) | OAuth bearer and app key in `x-client-id` | Use `NhTokenIssueRequest::mock` and `NhConfig::new` with the same origin. Pass issued credentials to the config and bind the account reference. Keep `NhEnv::Mock` and the default `dry_run`. | For NH Plug, pass `NH_API_BASE_URL` to `NhTokenIssueRequest::mock` and set `NhConfig.base_url` to `NH_MOCK_BASE_URL`. For `NhBrand::N2Plug`, use `NH_N2_API_BASE_URL` and `NH_N2_MOCK_BASE_URL`, respectively. Use the same brand and call `with_allow_official_mock_server(true)` on both objects. The optional `with_auth_base_url` accepts either origin (`moapi` or `api`) for that brand. |
| [GRVT](../quantus-connector/src/adapters/grvt) | API key login establishes a session. Orders use an EIP-712 signer and a linked subaccount. | Set `GrvtEnv::Testnet` and `with_endpoint_overrides(GrvtEndpointOverrides::single(origin))`. This routes login, trades and market data to one server. | Omitting overrides selects the testnet origins from `edge_origin()`, `trades_origin()` and `market_data_origin()` on `GrvtEnv::Testnet`. |
| [Hyperliquid](../quantus-connector/src/adapters/hyperliquid) | Address for user reads and an agent signer for exchange actions | Start with `HlConfig::new(HlEnv::Testnet)`, `with_feature_gate(HlFeatureGate::read_only_enabled())` and `with_base_url_override(origin)`. Apply the same origin to the terminal and order fixtures. | For reads, omit the override and use `with_approved_external_read_hosts(true)` with `HlEnv::Testnet`. Its API origin is `https://api.hyperliquid-testnet.xyz`. |

### Interpret the result before retrying

A successful HTTP response alone does not establish execution. Keep the original
intent key and inspect both the adapter outcome and the saved ledger state.

| Observation | Expected result | Next step |
| --- | --- | --- |
| NH token endpoint returns HTTP 401 | `Observed::Unknown` with `nh_token_http_status_401` | Check the credential setup. Do not infer an empty balance. |
| NH default order config | `PolicyRejected` with `nh_dry_run_active` before any claim or HTTP request | Leave the lock in place while testing reads. |
| NH rejects with `IGW40012` | `Rejected` persists. The same intent and payload return `AlreadyRecorded`. A changed quantity conflicts. | Correct the request and obtain fresh approval for a new intent. |
| GRVT signer fails after the claim | Dispatch reports `Unknown`, the ledger records `NotSent` and the server sees no request | Inspect the signer and the saved attempt. |
| GRVT returns HTTP 401 with code `1008` or HTTP 400 with `2090` | Definite rejection classified as `Auth` or `OpenOrdersLimit`, respectively | Resolve the cause. These cases trigger no automatic resubmission. |
| GRVT returns code `2012` | `Unknown` remains in the ledger on replay | Reconcile by client order ID before considering another order. |
| Hyperliquid reports a resting order | A replay returns `IdempotentReplay`. A full cancel uses a distinct nonce and the original order ID. | Reconcile the final status and any fills after the cancel acknowledgement. |
| Hyperliquid returns `status = err` with a nonempty message | `Rejected` with `hl_exchange_status_err` | Inspect the request before creating another intent. |
| Hyperliquid omits order statuses | `PendingReconcile` and ledger `Unknown`. Replay sends no second order. | Reconcile the frozen account before further submissions. |

## Other onboarding paths

The [broker configuration](../quantus-connector/src/broker_config.rs) covers 14 venues.
Six more have dedicated clients. The tables give 21 setup paths across those 20 venues
because [OKX exposes two authentication profiles](../quantus-connector/src/adapters/okx_auth.rs).

Use synthetic inputs and the local origin first. The constructor column shows the URL
argument and relevant switches. A dash in the last column means this guide covers
loopback only for that path. Named remote read examples require a separate configuration
with `with_approved_external_read_hosts(true)`. Keep that option off for local tests.

| Broker adapter | Authentication | Local constructor or setters | Optional external read origin |
| --- | --- | --- | --- |
| KIS | Bearer, app key and app secret | `KisConfig::new(origin, credentials, account)` | `https://openapivts.koreainvestment.com:29443` |
| DBFI | Bearer | `DbfiConfig::new(origin).with_access_token(token)` | — |
| KB | App key and bearer | `KbConfig::mock(origin, account, credentials)` | — |
| Meritz | App key, bearer and registered MAC header | `MeritzConfig::new(origin, credentials)` | — |
| Kiwoom | Bearer and app key | `KiwoomConfig::mock(credentials).with_base_url(origin)` | `KIWOOM_MOCK_BASE_URL` |
| LS | Persisted bearer | `LsConfig::new(origin, token)` | — |
| Toss | Bearer | `TossConfig::new(TossEnv::Mock, origin, credentials, sequence)` | — |
| Binance | API key and HMAC | Set both `with_spot_base_url(origin)` and `with_linear_base_url(origin)` on `BinanceConfig` | Spot uses `https://testnet.binance.vision` and linear uses `https://demo-fapi.binance.com` |
| Bitget | API key, HMAC and passphrase | `BitgetConfig::new(origin, credentials).with_demo(true)` | — |
| Bybit | API key and HMAC | `BybitConfig::new(origin, credentials)` | `https://api-testnet.bybit.com` |
| OKX API key | API key, HMAC and passphrase | `OkxConfig::new(origin, OkxAuthProfile::ApiKey(credentials))` in `Mode::Demo` | — |
| OKX OAuth | Bearer | `OkxConfig::new(origin, OkxAuthProfile::OAuth(credentials))` in `Mode::Demo` | — |

| Dedicated client | Authentication | Local constructor | Optional external read origin |
| --- | --- | --- | --- |
| Upbit | Signed JWT | `UpbitConfig::new(origin, credentials)` | — |
| Bithumb | Signed JWT with timestamp | `BithumbConfig::new(origin, credentials)` | — |
| Korbit | API key and HMAC | `KorbitConfig::new(origin, credentials)` | — |
| IBKR options | Client Portal session headers | `IbkrOptionsConfig::new(origin).with_session_headers(headers)` | `IBKR_SANDBOX_BASE_URL` |
| Saxo | Account key, app key and bearer | `SaxoConfig::new(Mode::Demo, origin, credentials)` | `SAXO_SIM_BASE_URL` |
| DigitalX | API key and HMAC | `DigitalXConfig::new(origin, credentials)` | — |

Run the workspace suite for these paths. The [external read host tests](../quantus-connector/tests/approved_external_read_hosts.rs)
check configuration acceptance locally. Passing those checks says nothing about remote
availability, account permissions or execution quality.

All trademarks belong to their respective owners, and this project is independent of and unaffiliated with the listed venues.
