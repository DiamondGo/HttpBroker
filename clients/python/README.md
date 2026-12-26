# HttpBroker Python clients

A consumer and a provider for HttpBroker written in Python, interoperable
with the Go broker, consumer and provider. They implement the tunnel
protocol in [docs/PROTOCOL.md](../../docs/PROTOCOL.md) on top of
[pollmux-py](https://github.com/DiamondGo/pollmux-py).

Status: in development; pre-release.

```sh
pip install ./clients/python

# provider: dials targets on its network
python -m httpbroker provider --broker-url https://broker.example.com --endpoint office

# consumer: local SOCKS5 proxy into that network
python -m httpbroker consumer --broker-url https://broker.example.com --endpoint office \
    --socks5-listen 127.0.0.1:1080
```

The bearer token is read from `--token` or `HTTPBROKER_TOKEN`. `--batch`
disables streamed download, for paths whose proxies buffer long responses.

Compared with the Go clients: transport is batch upload with batch or
streamed download (no streamed upload, WebSocket or resume), the provider
does not scrub headers, configuration is by flags only, and the consumer
passes a SOCKS client's half-close through the tunnel.

## Tests

```sh
pip install -e './clients/python[test]'
pytest clients/python/tests     # vectors in docs/vectors
pytest interop                  # Go broker with Go and Python peers (needs Go)
```
