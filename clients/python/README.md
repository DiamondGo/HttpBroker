# HttpBroker in Python

A consumer, a provider and a broker for HttpBroker written in Python,
interoperable with the Go and Rust ones in any combination. They implement
the tunnel protocol in [docs/PROTOCOL.md](../../docs/PROTOCOL.md) on top of
[pollmux-py](https://github.com/DiamondGo/pollmux-py).

Status: in development; pre-release.

```sh
pip install ./clients/python

# broker: where consumers and providers meet
python -m httpbroker broker --listen :8080 --token "$TOKEN" --status

# provider: dials targets on its network
python -m httpbroker provider --broker-url https://broker.example.com --endpoint office

# consumer: local SOCKS5 proxy into that network
python -m httpbroker consumer --broker-url https://broker.example.com --endpoint office \
    --socks5-listen 127.0.0.1:1080
```

The bearer token is read from `--token` or `HTTPBROKER_TOKEN`; a broker
given one requires it. `--batch` disables streamed download in a client,
for paths whose proxies buffer long responses, and makes a broker offer
batch polling only. Broker flags: `--listen`, `--poll-timeout`,
`--session-timeout`, `--status` (serve `GET /status`), `--redirect-url`
(answer unauthorized and unknown requests with a 302), `--tls-cert` and
`--tls-key`; see `python -m httpbroker --help`.

`-c FILE` reads a config file in the Go programs' format
([configs/](../../configs/)); flags override it, and the token falls back to
`HTTPBROKER_TOKEN` last (`--no-batch`, `--no-status` and
`--no-insecure-skip-verify` turn off what a file turns on). Without `-c` no
file is read. Keys for what this
implementation lacks (WebSocket, resume, coalescing, header scrubbing, the
Go transport tuning) are ignored, with an info line naming those that are
set; unknown keys get a warning.

```sh
python -m httpbroker broker -c configs/broker.yaml
python -m httpbroker consumer -c configs/consumer.yaml --endpoint office
```

Compared with the Go programs:

- transport: the clients use batch upload with batch or streamed download;
  the broker serves batch and streamed polling, streamed upload included.
  Neither offers WebSocket or resumable sessions, and both fall back when
  the other side asks for them;
- the provider does not scrub headers.

## Tests

```sh
pip install -e './clients/python[test]'
pytest clients/python/tests     # vectors in docs/vectors, config files included
pytest interop                  # Go, Python and Rust against each other (needs Go and Rust)
```
