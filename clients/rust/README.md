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

`-c FILE` reads a config file in the Go programs' format
([configs/](../../configs/)); flags override it, and the token falls back to
`HTTPBROKER_TOKEN` last (`--no-batch`, `--no-status` and
`--no-insecure-skip-verify` turn off what a file turns on). Without `-c` no
file is read. Every key the Go programs read is acted on — WebSocket and
resume (`tunnel.enable_websocket`, `tunnel.enable_resume`,
`transport.prefer_websocket`, `transport.prefer_resume`, ...), the upload
mode and probe, coalescing, poll grace and `provider.scrub_headers`
included; unknown keys get a warning.

```sh
httpbroker-rs broker -c configs/broker.yaml
httpbroker-rs consumer -c configs/consumer.yaml --endpoint office
```

The crate is also a library: `Broker` gives an axum `Router` to serve or
embed, and `Consumer` and `Provider` run on a caller's tokio runtime.

They do everything the Go programs do: batch, streamed (probed or not) and
WebSocket transports, resumable sessions that survive the connection to the
broker being cut, and the provider's header scrubbing.

## Tests

```sh
cd clients/rust && cargo test   # vectors in docs/vectors (config files included), and all three roles in process
pytest interop                  # from the repository root: Go, Python and Rust against each other
```
