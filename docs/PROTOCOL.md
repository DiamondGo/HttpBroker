# HttpBroker tunnel protocol

Revision **1.1.0** (tag `protocol-v1.1.0`).

This document specifies HttpBroker's application protocol: what consumers,
providers and the broker say to each other on top of a pollmux connection.
It is enough, together with the pollmux specification, to write a consumer,
provider or broker in another language that interoperates with the Go,
Python and Rust implementations in this repository.

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are to be
interpreted as described in RFC 2119.

## 1. Layering

```text
+-------------------------------------------------------------+
| tunnel streams: target header + raw TCP bytes  (this doc)   |
+-------------------------------------------------------------+
| yamux session                                               |
|   pollmux-spec YAMUX_PROFILE.md                             |
+-------------------------------------------------------------+
| pollmux connection: reliable ordered byte stream over HTTP  |
|   pollmux-spec PROTOCOL.md, protocol_version 1              |
+-------------------------------------------------------------+
```

Everything below the tunnel streams is the pollmux protocol, specified in
[pollmux-spec](https://github.com/DiamondGo/pollmux-spec), revision
[1.0.0](https://github.com/DiamondGo/pollmux-spec/tree/v1.0.0). This
document only adds what HttpBroker puts on top. The pollmux revision this
repository is tested against is the one pinned by the pollmux version in
`go.mod` (pollmux v0.2.5 pins 1.0.0).

## 2. Roles

- **Consumer**: accepts local connections (the Go implementation runs a
  SOCKS5 server) and asks the broker to carry each one to a target address
  reachable from a provider.
- **Provider**: dials target addresses on the consumer's behalf.
- **Broker**: the pollmux server. It pairs consumers and providers by
  **endpoint** name and relays streams between them.

An endpoint has at most one provider and any number of consumers. The broker
is the only HTTP server; consumers and providers are both pollmux clients,
and neither ever connects to the other.

## 3. Connect

Consumers and providers connect with pollmux's `POST {prefix}/connect`
(pollmux PROTOCOL.md §5), with prefix `/tunnel`. The `meta` object MUST
carry:

| Key | Value |
|---|---|
| `role` | `"consumer"` or `"provider"` |
| `endpoint` | endpoint name, 1 to 128 bytes |

A provider SHOULD also send:

| Key | Value |
|---|---|
| `provider_id` | at most 64 bytes, drawn at random once per provider process and sent on every connect (the implementations here use 16 random bytes in hex) |

A consumer's `provider_id` is ignored. Other `meta` keys are ignored and
echoed back, as pollmux specifies.

The broker answers:

| Condition | Status |
|---|---|
| authentication fails (§7) | 401, or 302 when redirect is configured |
| `role` or `endpoint` missing or empty | 400 |
| `role` is neither `consumer` nor `provider` | 400 |
| `endpoint` longer than 128 bytes | 400 |
| a provider's `provider_id` longer than 64 bytes | 400 |
| a provider whose endpoint has another provider (§5.1) | 409 |
| a consumer for a new endpoint when 1024 endpoints exist | 500 |
| otherwise | 200, per pollmux |

All other connect rules, including negotiation, are pollmux's.

A provider's connect is accepted **before** its registration is attempted
(§5.1), so a connect that answers 200 does not mean the provider is
registered: two providers connecting at once may both be accepted.

## 4. yamux roles

Each hop is its own pollmux connection carrying its own yamux session. The
broker terminates yamux on every hop; there is no end-to-end yamux session.

| Hop | yamux client (opens streams) | yamux server (accepts streams) |
|---|---|---|
| consumer – broker | consumer | broker |
| broker – provider | broker | provider |

Streams are only ever opened in these directions. A consumer MUST NOT
accept streams and a provider MUST NOT open them; the broker never accepts
streams from a provider. A stream opened the wrong way is never read by its
recipient.

## 5. Endpoints and pairing

### 5.1 Provider registration

A provider connecting to an endpoint that already has a provider is refused
with 409, unless both declare the same non-empty `provider_id`. The existing
provider is not affected.

When a provider session is set up, the broker registers it as the
endpoint's provider:

- If the endpoint's provider declared the same non-empty `provider_id`, it
  is the same provider reconnecting (for example after a network failure
  the broker has not noticed yet). The new session **replaces** the old
  one, and the broker closes the old session. Consumers stay attached and
  their later streams go to the new session; streams on the old session
  end with it. §5.2 does not apply to a replaced session.
- Otherwise, if the endpoint already has a provider (a race the connect
  check did not catch) or creating the endpoint would exceed 1024
  endpoints, registration fails and the broker closes the new session; the
  provider sees its session end (pollmux 410 or Gone) shortly after a
  successful connect. The existing provider is not affected.

A provider refused with 409 SHOULD keep reconnecting at a modest fixed
interval (the implementations here use 5 s), so that it stands by and takes
over once the endpoint's provider leaves. A provider whose session keeps
ending right after connecting SHOULD back off before reconnecting.

### 5.2 Provider departure

When a registered provider's session ends, whatever the reason, unless it
was replaced (§5.1), the broker
closes the yamux session of **every consumer** on that endpoint, which
closes their pollmux sessions too. Consumers see their session end and
reconnect. This is how a consumer learns that the provider went away.

### 5.3 Consumers without a provider

A consumer may connect before any provider exists for its endpoint. Streams
it opens are held by the broker, without a timeout, until a provider
registers (§6.2) or the consumer's session ends.

## 6. Tunnel streams

### 6.1 Target header

Every stream begins, in the direction of its opener, with a **target
header**:

```text
+--------+-------------------------------+
| len    | target                        |
| u8     | len bytes                     |
+--------+-------------------------------+
```

`target` is a TCP address in `host:port` form, the form of Go's
`net.JoinHostPort`: an IPv6 literal is bracketed (`[2001:db8::1]:443`), a
domain name is passed unresolved (`example.com:443`) and is resolved by the
provider. It is at most 255 bytes; a sender MUST refuse a longer target
instead of truncating it. The bytes are not otherwise validated: a target
the provider cannot dial fails at the dial (§6.4).

The header is not acknowledged. There is no dial-result byte or any other
response header in either direction.

### 6.2 Consumer

To carry a connection to `target`, the consumer opens a yamux stream to the
broker, writes the target header, and then relays raw bytes in both
directions. It MAY write payload immediately after the header, without
waiting for anything from the peer.

The Go consumer reports success to its SOCKS5 client as soon as the header
is written, before the target is dialed, and carries TCP only.

### 6.3 Broker

For each stream accepted from a consumer, the broker:

1. reads the target header;
2. waits for the endpoint's provider (§5.3);
3. opens a stream to the provider and writes the same target header;
4. relays bytes in both directions until both have ended (§6.5).

If the header cannot be read, the broker closes the consumer stream. If the
provider stream cannot be opened or the header cannot be written to it, the
broker closes the consumer stream without having relayed anything.

### 6.4 Provider

For each stream accepted from the broker, the provider reads the target
header and dials `target` over TCP. If the dial fails, it closes the stream
without writing anything. Otherwise it relays bytes between the stream and
the TCP connection.

Consequently a consumer cannot tell a failed dial from a target that closed
the connection without sending anything: both appear as end of stream with
no data.

The Go provider bounds the dial with its configured dial timeout, and can
rewrite identifying HTTP request headers on the way to the target
(`scrub_headers`). Both are local behaviour, not part of the protocol.

### 6.5 Closing

The two directions of a tunnel close independently:

- When one side's input ends (TCP FIN from the target, or end of stream from
  the consumer), that side half-closes the next hop's stream (yamux FIN),
  and so on to the far end, which half-closes its TCP connection
  (`CloseWrite`). Data in the other direction keeps flowing.
- A stream is finished when both directions have ended. An error on either
  side closes the stream.

An implementation MUST support half-close: HTTP clients that shut down their
write side after sending a request, and servers that keep sending after
reading EOF, are common.

## 7. Authentication

When the broker is configured with a token, every request under `/tunnel/`
— connect, poll, DELETE, WebSocket upgrade and resume — MUST carry
`Authorization: Bearer <token>`. pollmux clients send it on every request.

A request without a valid token gets **401** with body
`{"error":"unauthorized"}`, or, when the broker is configured to redirect
unauthorized requests, **302** to the configured location. Clients MUST NOT
follow the redirect (pollmux PROTOCOL.md §16.1); they report it as an
authentication failure.

Requests for paths the broker does not serve get 404, or the same 302 when
redirect is configured; a served path with the wrong method gets 405.

## 8. Broker liveness policy

These are broker behaviours a client can observe; they are not negotiated.

- **Broken poll eviction.** When a poll request on a **non-resumable**
  session ends because its connection dropped, and no new poll or transport
  attaches within about 5 s (checked every 2 s), the broker closes the
  session. pollmux's own `session_timeout_ms` eviction still applies
  otherwise. Resumable sessions are exempt and wait out their resume grace.
- **Detached resumable provider.** A resumable provider whose transport is
  down stays registered. Streams opened towards it during that time are
  delivered when it resumes, or fail if its grace expires.

Clients SHOULD poll again promptly after a dropped poll; pollmux clients do.

## 9. Status endpoint

When enabled, `GET /status` returns a JSON summary of endpoints and
sessions. It is for operators, unauthenticated and informational; its
fields may change between releases and clients MUST NOT depend on it.

## 10. Test vectors

[`vectors/`](vectors/) holds the normative vectors for this protocol, in the
same conventions as pollmux-spec's vectors:

- `stream_header.json`: target header encoding (§6.1).
- `connect_meta.json`: connect meta validation (§3).

They are generated from and checked against the Go implementation by
`internal/tunnelproto` (`go test ./internal/tunnelproto -update-vectors`
regenerates them).

`config.json` is not part of the protocol: it records how the Go programs
read their YAML config files (`configs/*.yaml` and the fixtures in
`vectors/config/`, files they refuse, and how plain YAML scalars decode), so
that the Python and Rust programs read them the same way. `go test ./internal/config -update-vectors` regenerates it.

## 11. Versioning

This protocol has no version field of its own: it rides on pollmux's
`protocol_version` and is versioned with this repository. Revisions of this
document use semantic versioning and are tagged `protocol-vMAJOR.MINOR.PATCH`
in this repository, independently of the programs' releases; another
implementation pins one of these tags and copies `docs/vectors/` from it.
A change that an older peer could not interoperate with would require a new
`meta` key advertising it, defaulting to the behaviour described here when
absent.

### Revision history

- **1.1.0**: `provider_id` connect meta; a second provider is refused with
  409 at connect instead of being closed after it; a provider reconnecting
  with its `provider_id` replaces its old session without disconnecting
  consumers. Peers of 1.0.0 interoperate: a provider without `provider_id`
  is treated as before except that it sees 409 instead of a closed session,
  which 1.0.0 clients handle as a failed connect and back off.
- **1.0.0**: first revision.
