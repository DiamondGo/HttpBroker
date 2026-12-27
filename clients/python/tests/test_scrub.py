import pytest

from httpbroker.scrub import Scrubber


def run(*writes: bytes) -> tuple[bytes, Scrubber]:
    s = Scrubber()
    return b"".join(s.feed(w) for w in writes), s


def scrubbed(*writes: str) -> str:
    return run(*(w.encode() for w in writes))[0].decode()


def test_strips_proxy_headers():
    req = "GET /index.html HTTP/1.1\r\nHost: example.com\r\nX-Forwarded-For: 1.2.3.4\r\nVia: proxy1\r\nUser-Agent: test\r\n\r\n"
    assert scrubbed(req) == "GET /index.html HTTP/1.1\r\nHost: example.com\r\nUser-Agent: test\r\n\r\n"


def test_post_body_with_header_like_lines_is_kept():
    body = "2024-01-01 request log\nVia: internal-proxy (spoofed line in body)\nX-Forwarded-For: 9.9.9.9\nend\n"
    head = f"POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Type: text/plain\r\nContent-Length: {len(body)}\r\n"
    assert scrubbed(f"{head}X-Real-IP: 1.1.1.1\r\n\r\n{body}") == f"{head}\r\n{body}"


def test_keep_alive_second_request_is_scrubbed():
    first = "POST /a HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\nForwarded: for=1.2.3.4\r\n\r\nhello"
    second = "GET /b HTTP/1.1\r\nHost: example.com\r\nProxy-Authorization: Basic xyz\r\n\r\n"
    assert scrubbed(first, second) == (
        "POST /a HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: example.com\r\n\r\n"
    )


def test_body_starting_with_a_method_is_kept():
    body = "GET / HTTP/1.1\r\nHost: captured\r\nVia: should-stay-in-body\r\n\r\n"
    req = f"POST /capture HTTP/1.1\r\nHost: example.com\r\nContent-Length: {len(body)}\r\n\r\n{body}"
    assert scrubbed(req) == req


def test_chunked_body_passes_through():
    req = "POST /chunked HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\nVia: proxy1\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
    assert scrubbed(req) == (
        "POST /chunked HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
    )


def test_tls_passes_through():
    hello = bytes([0x16, 0x03, 0x01, 0x02, 0x00]) + b"Via:x"
    assert run(hello)[0] == hello


def test_headers_split_across_writes():
    full = b"GET /x HTTP/1.1\r\nHost: example.com\r\nVia: split\r\n\r\n"
    assert run(*(full[i : i + 1] for i in range(len(full))))[0] == b"GET /x HTTP/1.1\r\nHost: example.com\r\n\r\n"


@pytest.mark.parametrize("parts", [("G", "RPC binary payload"), ("GE", "neric protocol payload")])
def test_partial_method_mismatch_passes_through(parts):
    s = Scrubber()
    assert s.feed(parts[0].encode()) == b"", "an ambiguous method prefix is held"
    assert s.feed(parts[1].encode()) == "".join(parts).encode()
    assert s.pass_through


def test_split_mid_body():
    body = "0123456789"
    req = f"POST /b HTTP/1.1\r\nHost: example.com\r\nContent-Length: 10\r\nX-Proxy-ID: 7\r\n\r\n{body}"
    split = len(req) - len(body) + 3
    assert scrubbed(req[:split], req[split:]) == (
        f"POST /b HTTP/1.1\r\nHost: example.com\r\nContent-Length: 10\r\n\r\n{body}"
    )


def test_pipelined_requests():
    full = "POST /1 HTTP/1.1\r\nHost: e\r\nContent-Length: 2\r\nVia: a\r\n\r\nabGET /2 HTTP/1.1\r\nHost: e\r\nVia: b\r\n\r\n"
    assert scrubbed(full) == "POST /1 HTTP/1.1\r\nHost: e\r\nContent-Length: 2\r\n\r\nabGET /2 HTTP/1.1\r\nHost: e\r\n\r\n"


def test_content_length_zero_stays_at_boundary():
    full = "PUT /z HTTP/1.1\r\nHost: e\r\nContent-Length: 0\r\nVia: a\r\n\r\nGET /after HTTP/1.1\r\nHost: e\r\nVia: b\r\n\r\n"
    assert scrubbed(full) == "PUT /z HTTP/1.1\r\nHost: e\r\nContent-Length: 0\r\n\r\nGET /after HTTP/1.1\r\nHost: e\r\n\r\n"


def test_body_tail_then_next_request():
    got = scrubbed(
        "POST /a HTTP/1.1\r\nHost: e\r\nContent-Length: 5\r\nVia: a\r\n\r\nhel",
        "loGET /b HTTP/1.1\r\nHost: e\r\nVia: b\r\n\r\n",
    )
    assert got == "POST /a HTTP/1.1\r\nHost: e\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: e\r\n\r\n"


def test_finish_flushes_held_bytes():
    s = Scrubber()
    assert s.feed(b"GET /x HTTP/1.1\r\nHost") == b""
    assert s.finish() == b"GET /x HTTP/1.1\r\nHost"
