# Security policy

This library handles broker credentials and order requests, so please report problems privately.

## Reporting

Use **Report a vulnerability** on this repository's *Security* tab (GitHub private vulnerability
reporting). Do not open a public issue, and do not include real keys, tokens or account numbers.

Useful details: the affected version or commit, the venue, and a reproduction against a loopback
server such as the ones in `quantus-connector/tests/`.

## What counts as a vulnerability

- A way to call an order method through `Broker<ReadOnly>`, or to obtain a `Broker<WriteCapable>`,
  `WritePermit` or `ConfirmedIntent` from outside the crate.
- An order client that reaches a host its allowlist should refuse.
- An order sent while `allow_real_orders` is `false`.
- One approved intent producing more than one order request.
- A credential, token, signature or account number in an error, `Debug` output or log line.
- An unclear broker reply reported as a confirmed fill, balance or cancellation.

## Supported versions

The latest commit on `main`. Nothing has been published to crates.io yet.

## Using it safely

- Issue API keys with read-only scope unless you need orders, and restrict them by IP address.
- Wrap secrets in `qb_types::Secret`. It prints as `[REDACTED]`.
- Keep credentials out of source control. Tests use synthetic data and public signing vectors.
