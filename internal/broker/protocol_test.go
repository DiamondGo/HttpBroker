package broker

// Tests of the application protocol in docs/PROTOCOL.md against a real
// broker. The consumers and providers here are bare pollmux connections and
// yamux sessions that speak the wire format by hand, not the consumer and
// provider packages, so these tests pin the protocol rather than the Go
// clients.

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/DiamondGo/pollmux"
	"github.com/hashicorp/yamux"
	"go.uber.org/zap"
)

const protocolAddr = "127.0.0.1:18110"

func startProtocolBroker(t *testing.T) (string, *Server) {
	t.Helper()
	srv := NewServer(Config{
		ListenAddr:     protocolAddr,
		PollTimeout:    time.Second,
		SessionTimeout: time.Minute,
	}, zap.NewNop())
	started := make(chan error, 1)
	go func() { started <- srv.Start() }()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		srv.Stop(ctx)
	})
	waitForServerReady(t, protocolAddr)
	select {
	case err := <-started:
		t.Fatalf("broker failed to start: %v", err)
	case <-time.After(50 * time.Millisecond):
	}
	return "http://" + protocolAddr, srv
}

func (s *Server) waitingStreams(endpoint string) int {
	ep, ok := s.registry.GetEndpoint(endpoint)
	if !ok {
		return 0
	}
	ep.mu.RLock()
	defer ep.mu.RUnlock()
	return ep.waiters
}

// dialHop connects a bare client hop and returns its yamux session: a
// consumer is the yamux client, a provider the yamux server (§4).
func dialHop(t *testing.T, url, role, endpoint string) (pollmux.Conn, *yamux.Session) {
	t.Helper()
	return dialHopMeta(t, url, map[string]string{"role": role, "endpoint": endpoint})
}

func dialHopMeta(t *testing.T, url string, meta map[string]string) (pollmux.Conn, *yamux.Session) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	conn, err := (&pollmux.Connector{BaseURL: url, Meta: meta}).Connect(ctx)
	if err != nil {
		t.Fatal(err)
	}
	newSession := pollmux.ClientSession
	if meta["role"] == "provider" {
		newSession = pollmux.ServerSession
	}
	sess, err := newSession(conn)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { sess.Close(); conn.Close() })
	return conn, sess
}

func acceptStream(t *testing.T, sess *yamux.Session) *yamux.Stream {
	t.Helper()
	type result struct {
		st  *yamux.Stream
		err error
	}
	ch := make(chan result, 1)
	go func() {
		st, err := sess.AcceptStream()
		ch <- result{st, err}
	}()
	select {
	case r := <-ch:
		if r.err != nil {
			t.Fatal(r.err)
		}
		return r.st
	case <-time.After(5 * time.Second):
		t.Fatal("no stream arrived")
		return nil
	}
}

func readN(t *testing.T, r io.Reader, n int) []byte {
	t.Helper()
	b := make([]byte, n)
	if _, err := io.ReadFull(r, b); err != nil {
		t.Fatal(err)
	}
	return b
}

func waitClosed(t *testing.T, what string, sess *yamux.Session) {
	t.Helper()
	select {
	case <-sess.CloseChan():
	case <-time.After(5 * time.Second):
		t.Fatalf("%s was not closed", what)
	}
}

func TestProtocolConnectMeta(t *testing.T) {
	b, err := os.ReadFile("../../docs/vectors/connect_meta.json")
	if err != nil {
		t.Fatal(err)
	}
	var f struct {
		Cases []struct {
			Name   string            `json:"name"`
			Meta   map[string]string `json:"meta"`
			Status int               `json:"status"`
		} `json:"cases"`
	}
	if err := json.Unmarshal(b, &f); err != nil {
		t.Fatal(err)
	}
	url, _ := startProtocolBroker(t)
	for _, c := range f.Cases {
		t.Run(c.Name, func(t *testing.T) {
			body, _ := json.Marshal(map[string]any{"protocol_version": 1, "meta": c.Meta})
			resp, err := http.Post(url+"/tunnel/connect", "application/json", bytes.NewReader(body))
			if err != nil {
				t.Fatal(err)
			}
			var cr pollmux.ConnectResponse
			json.NewDecoder(resp.Body).Decode(&cr)
			resp.Body.Close()
			if resp.StatusCode != c.Status {
				t.Fatalf("connect = %d, want %d", resp.StatusCode, c.Status)
			}
			if cr.SessionID != "" {
				req, _ := http.NewRequest(http.MethodDelete, url+"/tunnel/"+cr.SessionID, nil)
				if resp, err := http.DefaultClient.Do(req); err == nil {
					resp.Body.Close()
				}
			}
		})
	}
}

// TestProtocolStreamRelay covers §6: the header reaches the provider byte
// for byte, payload may follow it without waiting, and each direction
// half-closes independently.
func TestProtocolStreamRelay(t *testing.T) {
	url, _ := startProtocolBroker(t)
	_, provider := dialHop(t, url, "provider", "relay")
	_, consumer := dialHop(t, url, "consumer", "relay")

	header := append([]byte{18}, "[2001:db8::1]:8443"...)
	st, err := consumer.OpenStream()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := st.Write(append(header, "request"...)); err != nil {
		t.Fatal(err)
	}
	if err := st.Close(); err != nil {
		t.Fatal(err)
	}

	ps := acceptStream(t, provider)
	if got := readN(t, ps, len(header)); !bytes.Equal(got, header) {
		t.Fatalf("provider header = %q, want %q", got, header)
	}
	rest, err := io.ReadAll(ps)
	if err != nil || string(rest) != "request" {
		t.Fatalf("provider payload = %q, %v; want the consumer's bytes then end of stream", rest, err)
	}

	if _, err := io.WriteString(ps, "response after the consumer's half-close"); err != nil {
		t.Fatalf("provider write after half-close: %v", err)
	}
	ps.Close()
	reply, err := io.ReadAll(st)
	if err != nil || string(reply) != "response after the consumer's half-close" {
		t.Fatalf("consumer reply = %q, %v", reply, err)
	}
}

// TestProtocolConsumerBeforeProvider covers §5.3.
func TestProtocolConsumerBeforeProvider(t *testing.T) {
	url, srv := startProtocolBroker(t)
	_, consumer := dialHop(t, url, "consumer", "early")
	st, err := consumer.OpenStream()
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()
	if _, err := st.Write(append([]byte{9}, "early:123"...)); err != nil {
		t.Fatal(err)
	}
	waitFor(t, 5*time.Second, "the stream held for a provider", func() bool {
		return srv.waitingStreams("early") == 1
	})

	_, provider := dialHop(t, url, "provider", "early")
	ps := acceptStream(t, provider)
	if got := readN(t, ps, 10); string(got[1:]) != "early:123" {
		t.Fatalf("held stream header = %q", got)
	}
}

// TestProtocolDuplicateProvider covers §5.1.
func TestProtocolDuplicateProvider(t *testing.T) {
	url, srv := startProtocolBroker(t)
	_, first := dialHopMeta(t, url, map[string]string{"role": "provider", "endpoint": "dup", "provider_id": "a"})
	waitFor(t, 5*time.Second, "provider registered", func() bool { return srv.registry.HasProvider("dup") })
	for _, id := range []string{"", "b"} {
		meta := map[string]string{"role": "provider", "endpoint": "dup"}
		if id != "" {
			meta["provider_id"] = id
		}
		_, err := (&pollmux.Connector{BaseURL: url, Meta: meta}).Connect(context.Background())
		if err == nil || !strings.Contains(err.Error(), "status 409") {
			t.Fatalf("second provider (provider_id %q) connect = %v, want 409", id, err)
		}
	}

	_, consumer := dialHop(t, url, "consumer", "dup")
	st, err := consumer.OpenStream()
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()
	st.Write(append([]byte{5}, "x:123"...))
	acceptStream(t, first)
}

// TestProtocolProviderReconnect covers §5.1: a provider reconnecting with
// its provider_id replaces its previous session; consumers stay attached and
// reach it.
func TestProtocolProviderReconnect(t *testing.T) {
	url, srv := startProtocolBroker(t)
	meta := map[string]string{"role": "provider", "endpoint": "re", "provider_id": "same"}
	_, old := dialHopMeta(t, url, meta)
	_, consumer := dialHop(t, url, "consumer", "re")
	waitFor(t, 5*time.Second, "provider and consumer registered", func() bool {
		return srv.registry.HasProvider("re") && srv.registry.ConsumerCount("re") == 1
	})

	_, replacement := dialHopMeta(t, url, meta)
	waitClosed(t, "the replaced provider session", old)
	st, err := consumer.OpenStream()
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()
	st.Write(append([]byte{5}, "x:123"...))
	acceptStream(t, replacement)
	select {
	case <-consumer.CloseChan():
		t.Fatal("the consumer was closed by its provider's reconnect")
	default:
	}
}

// TestProtocolProviderDeparture covers §5.2.
func TestProtocolProviderDeparture(t *testing.T) {
	url, srv := startProtocolBroker(t)
	pconn, provider := dialHop(t, url, "provider", "gone")
	_, c1 := dialHop(t, url, "consumer", "gone")
	_, c2 := dialHop(t, url, "consumer", "gone")
	waitFor(t, 5*time.Second, "provider and both consumers registered", func() bool {
		return srv.registry.HasProvider("gone") && srv.registry.ConsumerCount("gone") == 2
	})

	provider.Close()
	pconn.Close()
	waitClosed(t, "the first consumer's session", c1)
	waitClosed(t, "the second consumer's session", c2)
}
