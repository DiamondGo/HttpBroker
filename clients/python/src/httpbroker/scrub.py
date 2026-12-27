"""The provider's scrub_headers: strips proxy-revealing headers from plain
HTTP requests on their way to the target, as the Go provider's ScrubConn
does. TLS and other non-HTTP traffic passes through unchanged.

A request-boundary state machine, because a keep-alive connection carries
many requests: at a boundary the bytes are inspected, an HTTP request's
headers are buffered until CRLF CRLF, scrubbed, and its body is passed
through by Content-Length (or, when the length is not trackable, the
connection switches to pass-through) so body bytes are never taken for
headers.
"""

from __future__ import annotations

PROXY_HEADERS = (
    b"x-forwarded-for",
    b"x-real-ip",
    b"via",
    b"forwarded",
    b"proxy-connection",
    b"proxy-authorization",
    b"x-proxy-id",
)

HTTP_METHODS = (b"GET ", b"POST ", b"PUT ", b"DELETE ", b"HEAD ", b"OPTIONS ", b"PATCH ", b"CONNECT ")

# Header bytes buffered at most before a stream that merely starts like an
# HTTP method is passed through instead.
MAX_HEADER_BYTES = 64 << 10

_NONE, _PASS_THROUGH = -1, -2


class Scrubber:
    def __init__(self) -> None:
        self.pass_through = False
        self._skip_body = 0
        self._buf = bytearray()

    def feed(self, p: bytes) -> bytes:
        """Takes the next bytes towards the target and returns what to send
        now; an incomplete request header is held back."""
        out = bytearray()
        self._feed(memoryview(p), out)
        return bytes(out)

    def finish(self) -> bytes:
        """Whatever is still held back, for when the stream ends."""
        out = bytes(self._buf)
        self._buf.clear()
        return out

    def _feed(self, p: memoryview, out: bytearray) -> None:
        while True:
            if self.pass_through:
                out += p
                return
            if not p:
                return
            if self._skip_body:
                n = min(len(p), self._skip_body)
                out += p[:n]
                self._skip_body -= n
                p = p[n:]
                if not p:
                    return
            if not self._buf and not _looks_like_http_request(p):
                self.pass_through = True
                out += p
                return
            rest = self._absorb(p, out)
            if not rest:
                return
            p = memoryview(rest)

    def _absorb(self, p: memoryview, out: bytearray) -> bytes:
        self._buf += p
        if not _looks_like_http_request(self._buf):
            out += self._buf
            self._buf.clear()
            self.pass_through = True
            return b""
        end = self._buf.find(b"\r\n\r\n")
        if end < 0:
            if len(self._buf) > MAX_HEADER_BYTES:
                out += self._buf
                self._buf.clear()
                self.pass_through = True
            return b""
        header, rest = bytes(self._buf[: end + 4]), bytes(self._buf[end + 4 :])
        self._buf.clear()
        out += _scrub_proxy_headers(header)
        plan = _body_plan(header)
        if plan == _PASS_THROUGH:
            self.pass_through = True
        elif plan > 0:
            self._skip_body = plan
        return rest


def _body_plan(header: bytes) -> int:
    content_length, chunked, conn_close = None, False, False
    for line in header.split(b"\n"):
        line = line.rstrip(b"\r")
        ci = line.find(b":")
        if ci <= 0:
            continue
        name, value = line[:ci].lower(), line[ci + 1 :].strip()
        if name == b"content-length":
            try:
                n = int(value)
            except ValueError:
                continue
            if n >= 0:
                content_length = n
        elif name == b"transfer-encoding":
            chunked = True
        elif name == b"connection":
            conn_close = b"close" in value.lower()
    if conn_close or chunked:
        return _PASS_THROUGH
    return _NONE if content_length is None else content_length


def _looks_like_http_request(p: bytes | bytearray | memoryview) -> bool:
    """Whether p could start an HTTP request: it starts with a method token,
    or is a prefix of one."""
    head = bytes(p[:8])
    return any(m.startswith(head) if len(head) < len(m) else head.startswith(m) for m in HTTP_METHODS)


def _scrub_proxy_headers(header: bytes) -> bytes:
    """Drops proxy header lines from a header block ending in CRLF CRLF."""
    return b"\r\n".join(line for line in header.split(b"\r\n") if not _is_proxy_header(line))


def _is_proxy_header(line: bytes) -> bool:
    ci = line.find(b":")
    return ci > 0 and line[:ci].lower() in PROXY_HEADERS
