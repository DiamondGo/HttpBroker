# HttpBroker in Rust

A consumer, a provider and a broker for HttpBroker written in Rust,
interoperable with the Go and Python ones in any combination. They implement
the tunnel protocol in [docs/PROTOCOL.md](../../docs/PROTOCOL.md) on top of
[pollmux-rs](https://github.com/DiamondGo/pollmux-rs).

Status: in development; pre-release.

```sh
cargo install --path clients/rust

httpbroker-rs broker --listen :8080 --token "$TOKEN" --status
httpbroker-rs provider --broker-url https://broker.example.com --endpoint office
httpbroker-rs consumer --broker-url https://broker.example.com --endpoint office \
    --socks5-listen 127.0.0.1:1080
```

The flags are the Python programs' (`httpbroker-rs --help`): the token comes
from `--token` or `HTTPBROKER_TOKEN`, `--batch` turns off streamed download
in a client and streamed polling in a broker, and the broker takes
`--listen`, `--poll-timeout`, `--session-timeout`, `--status`,
`--redirect-url`, `--tls-cert` and `--tls-key`.

The crate is also a library: `Broker` gives an axum `Router` to serve or
embed, and `Consumer` and `Provider` run on a caller's tokio runtime.

Compared with the Go programs: the clients use batch upload with batch or
streamed download, the broker serves batch and streamed polling (streamed
upload included), neither offers WebSocket or resumable sessions, the
provider does not scrub headers, and configuration is by flags only.

## Tests

```sh
cd clients/rust && cargo test   # vectors in docs/vectors, and all three roles in process
pytest interop                  # from the repository root: Go, Python and Rust against each other
```
