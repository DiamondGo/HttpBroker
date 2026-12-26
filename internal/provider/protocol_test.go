package provider

import (
	"io"
	"net"
	"testing"
	"time"

	"github.com/DiamondGo/HttpBroker/internal/tunnelproto"
	"go.uber.org/zap"
)

// A target that cannot be dialed ends the stream with no data
// (docs/PROTOCOL.md §6.4).
func TestHandleDialFailureEndsStreamWithoutData(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	refused := ln.Addr().String()
	ln.Close()

	broker, provider := net.Pipe()
	go NewStreamHandler(time.Second, false, zap.NewNop()).Handle(provider)
	if err := tunnelproto.WriteTarget(broker, refused); err != nil {
		t.Fatal(err)
	}
	broker.SetReadDeadline(time.Now().Add(5 * time.Second))
	got, err := io.ReadAll(broker)
	if err != nil || len(got) != 0 {
		t.Fatalf("stream after failed dial = %q, %v; want end of stream with no data", got, err)
	}
}
