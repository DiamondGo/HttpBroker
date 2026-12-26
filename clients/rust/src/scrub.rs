//! The provider's `scrub_headers`: strips proxy-revealing headers from plain
//! HTTP requests on their way to the target, as the Go provider's ScrubConn
//! does. TLS and other non-HTTP traffic passes through unchanged.
//!
//! A request-boundary state machine, because a keep-alive connection carries
//! many requests: at a boundary the bytes are inspected, an HTTP request's
//! headers are buffered until `\r\n\r\n`, scrubbed, and its body is passed
//! through by Content-Length (or, when the length is not trackable, the
//! connection switches to pass-through) so body bytes are never taken for
//! headers.

const PROXY_HEADERS: &[&str] =
    &["X-Forwarded-For", "X-Real-IP", "Via", "Forwarded", "Proxy-Connection", "Proxy-Authorization", "X-Proxy-ID"];

const HTTP_METHODS: &[&str] = &["GET ", "POST ", "PUT ", "DELETE ", "HEAD ", "OPTIONS ", "PATCH ", "CONNECT "];

/// Header bytes buffered at most before a stream that merely starts like an
/// HTTP method is passed through instead.
const MAX_HEADER_BYTES: usize = 64 << 10;

#[derive(Debug, Default)]
pub struct Scrubber {
    pass_through: bool,
    skip_body: usize,
    buf: Vec<u8>,
}

impl Scrubber {
    /// Takes the next bytes towards the target and appends what to send now
    /// to `out`; an incomplete request header is held back.
    pub fn feed(&mut self, mut p: &[u8], out: &mut Vec<u8>) {
        if self.pass_through {
            out.extend_from_slice(p);
            return;
        }
        if p.is_empty() {
            return;
        }
        if self.skip_body > 0 {
            let n = p.len().min(self.skip_body);
            out.extend_from_slice(&p[..n]);
            self.skip_body -= n;
            p = &p[n..];
            if p.is_empty() {
                return;
            }
        }
        if self.buf.is_empty() && !looks_like_http_request(p) {
            self.pass_through = true;
            out.extend_from_slice(p);
            return;
        }
        self.absorb(p, out);
    }

    /// Whatever is still held back, for when the stream ends.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.buf);
    }

    fn absorb(&mut self, p: &[u8], out: &mut Vec<u8>) {
        self.buf.extend_from_slice(p);
        if !looks_like_http_request(&self.buf) {
            out.append(&mut self.buf);
            self.pass_through = true;
            return;
        }
        let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            if self.buf.len() > MAX_HEADER_BYTES {
                out.append(&mut self.buf);
                self.pass_through = true;
            }
            return;
        };
        let rest = self.buf.split_off(end + 4);
        let header = std::mem::take(&mut self.buf);
        out.extend_from_slice(&scrub_proxy_headers(&header));
        match body_plan(&header) {
            Body::Length(n) => self.skip_body = n,
            Body::PassThrough => self.pass_through = true,
            Body::None => {}
        }
        if !rest.is_empty() {
            self.feed(&rest, out);
        }
    }
}

enum Body {
    /// No body; the next bytes start the next request.
    None,
    Length(usize),
    /// A body whose length is not trackable.
    PassThrough,
}

fn body_plan(header: &[u8]) -> Body {
    let (mut content_length, mut chunked, mut conn_close) = (None, false, false);
    let mut rest = header;
    while let Some(i) = rest.iter().position(|&c| c == b'\n') {
        let mut line = &rest[..i];
        rest = &rest[i + 1..];
        while let [l @ .., b'\r'] = line {
            line = l;
        }
        let Some(ci) = line.iter().position(|&c| c == b':').filter(|&ci| ci > 0) else { continue };
        let (name, value) = (&line[..ci], line[ci + 1..].trim_ascii());
        if name.eq_ignore_ascii_case(b"content-length") {
            if let Some(n) = std::str::from_utf8(value).ok().and_then(|v| v.parse::<i64>().ok()).filter(|n| *n >= 0) {
                content_length = Some(n as usize);
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            chunked = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            conn_close = String::from_utf8_lossy(value).to_lowercase().contains("close");
        }
    }
    match content_length {
        _ if conn_close || chunked => Body::PassThrough,
        Some(n) => Body::Length(n),
        None => Body::None,
    }
}

/// Whether `p` could start an HTTP request: it starts with a method token,
/// or is a prefix of one.
fn looks_like_http_request(p: &[u8]) -> bool {
    HTTP_METHODS.iter().any(|m| {
        let m = m.as_bytes();
        if p.len() < m.len() { m.starts_with(p) } else { p.starts_with(m) }
    })
}

/// Drops proxy header lines from a header block ending in `\r\n\r\n`.
fn scrub_proxy_headers(header: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(header.len());
    let mut first = true;
    for line in split_crlf(header) {
        if is_proxy_header(line) {
            continue;
        }
        if !first {
            out.extend_from_slice(b"\r\n");
        }
        first = false;
        out.extend_from_slice(line);
    }
    out
}

fn split_crlf(mut s: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    while let Some(i) = s.windows(2).position(|w| w == b"\r\n") {
        parts.push(&s[..i]);
        s = &s[i + 2..];
    }
    parts.push(s);
    parts
}

fn is_proxy_header(line: &[u8]) -> bool {
    PROXY_HEADERS.iter().any(|h| {
        let n = h.len() + 1;
        line.len() >= n && line[..h.len()].eq_ignore_ascii_case(h.as_bytes()) && line[h.len()] == b':'
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(writes: &[&[u8]]) -> (Vec<u8>, Scrubber) {
        let mut s = Scrubber::default();
        let mut out = Vec::new();
        for w in writes {
            s.feed(w, &mut out);
        }
        (out, s)
    }

    fn scrubbed(writes: &[&str]) -> String {
        let w: Vec<&[u8]> = writes.iter().map(|s| s.as_bytes()).collect();
        String::from_utf8(run(&w).0).unwrap()
    }

    #[test]
    fn strips_proxy_headers() {
        let req = "GET /index.html HTTP/1.1\r\nHost: example.com\r\nX-Forwarded-For: 1.2.3.4\r\nVia: proxy1\r\nUser-Agent: test\r\n\r\n";
        assert_eq!(scrubbed(&[req]), "GET /index.html HTTP/1.1\r\nHost: example.com\r\nUser-Agent: test\r\n\r\n");
    }

    #[test]
    fn post_body_with_header_like_lines_is_kept() {
        let body =
            "2024-01-01 request log\nVia: internal-proxy (spoofed line in body)\nX-Forwarded-For: 9.9.9.9\nend\n";
        let head = format!(
            "POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n",
            body.len()
        );
        let req = format!("{head}X-Real-IP: 1.1.1.1\r\n\r\n{body}");
        assert_eq!(scrubbed(&[&req]), format!("{head}\r\n{body}"));
    }

    #[test]
    fn keep_alive_second_request_is_scrubbed() {
        let first = "POST /a HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\nForwarded: for=1.2.3.4\r\n\r\nhello";
        let second = "GET /b HTTP/1.1\r\nHost: example.com\r\nProxy-Authorization: Basic xyz\r\n\r\n";
        assert_eq!(
            scrubbed(&[first, second]),
            "POST /a HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: example.com\r\n\r\n"
        );
    }

    #[test]
    fn body_starting_with_a_method_is_kept() {
        let body = "GET / HTTP/1.1\r\nHost: captured\r\nVia: should-stay-in-body\r\n\r\n";
        let req =
            format!("POST /capture HTTP/1.1\r\nHost: example.com\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        assert_eq!(scrubbed(&[&req]), req);
    }

    #[test]
    fn chunked_body_passes_through() {
        let req = "POST /chunked HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\nVia: proxy1\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        assert_eq!(
            scrubbed(&[req]),
            "POST /chunked HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
        );
    }

    #[test]
    fn tls_passes_through() {
        let hello: &[u8] = &[0x16, 0x03, 0x01, 0x02, 0x00, b'V', b'i', b'a', b':', b'x'];
        assert_eq!(run(&[hello]).0, hello);
    }

    #[test]
    fn headers_split_across_writes() {
        let full = "GET /x HTTP/1.1\r\nHost: example.com\r\nVia: split\r\n\r\n";
        let bytes: Vec<&[u8]> = full.as_bytes().chunks(1).collect();
        assert_eq!(run(&bytes).0, b"GET /x HTTP/1.1\r\nHost: example.com\r\n\r\n");
    }

    #[test]
    fn partial_method_mismatch_passes_through() {
        for parts in [["G", "RPC binary payload"], ["GE", "neric protocol payload"]] {
            let mut s = Scrubber::default();
            let mut out = Vec::new();
            s.feed(parts[0].as_bytes(), &mut out);
            assert!(out.is_empty(), "an ambiguous method prefix is held");
            s.feed(parts[1].as_bytes(), &mut out);
            assert_eq!(out, parts.concat().as_bytes());
            assert!(s.pass_through);
        }
    }

    #[test]
    fn split_mid_body() {
        let body = "0123456789";
        let req = format!("POST /b HTTP/1.1\r\nHost: example.com\r\nContent-Length: 10\r\nX-Proxy-ID: 7\r\n\r\n{body}");
        let split = req.len() - body.len() + 3;
        assert_eq!(
            scrubbed(&[&req[..split], &req[split..]]),
            format!("POST /b HTTP/1.1\r\nHost: example.com\r\nContent-Length: 10\r\n\r\n{body}")
        );
    }

    #[test]
    fn pipelined_requests() {
        let full = "POST /1 HTTP/1.1\r\nHost: e\r\nContent-Length: 2\r\nVia: a\r\n\r\nabGET /2 HTTP/1.1\r\nHost: e\r\nVia: b\r\n\r\n";
        assert_eq!(
            scrubbed(&[full]),
            "POST /1 HTTP/1.1\r\nHost: e\r\nContent-Length: 2\r\n\r\nabGET /2 HTTP/1.1\r\nHost: e\r\n\r\n"
        );
    }

    #[test]
    fn content_length_zero_stays_at_boundary() {
        let full = "PUT /z HTTP/1.1\r\nHost: e\r\nContent-Length: 0\r\nVia: a\r\n\r\nGET /after HTTP/1.1\r\nHost: e\r\nVia: b\r\n\r\n";
        assert_eq!(
            scrubbed(&[full]),
            "PUT /z HTTP/1.1\r\nHost: e\r\nContent-Length: 0\r\n\r\nGET /after HTTP/1.1\r\nHost: e\r\n\r\n"
        );
    }

    #[test]
    fn body_tail_then_next_request() {
        let got = scrubbed(&[
            "POST /a HTTP/1.1\r\nHost: e\r\nContent-Length: 5\r\nVia: a\r\n\r\nhel",
            "loGET /b HTTP/1.1\r\nHost: e\r\nVia: b\r\n\r\n",
        ]);
        assert_eq!(
            got,
            "POST /a HTTP/1.1\r\nHost: e\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: e\r\n\r\n"
        );
    }

    #[test]
    fn finish_flushes_held_bytes() {
        let mut s = Scrubber::default();
        let mut out = Vec::new();
        s.feed(b"GET /x HTTP/1.1\r\nHost", &mut out);
        assert!(out.is_empty());
        s.finish(&mut out);
        assert_eq!(out, b"GET /x HTTP/1.1\r\nHost");
    }
}
