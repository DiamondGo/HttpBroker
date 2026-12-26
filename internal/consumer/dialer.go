package consumer

import (
	"context"
	"fmt"
	"net"

	"github.com/DiamondGo/HttpBroker/internal/tunnelproto"
	"github.com/hashicorp/yamux"
	"go.uber.org/zap"
)

// NoopResolver implements go-socks5's NameResolver interface.
// It returns the hostname as-is without DNS lookup, ensuring domain names
// are passed through the tunnel to be resolved by the provider's DNS.
type NoopResolver struct{}

// Resolve returns the hostname without resolving it.
// The go-socks5 library calls this when a CONNECT request uses a domain name.
// We return nil IP so that AddrSpec.String() falls back to the FQDN, ensuring
// the original domain name is passed through the tunnel to be resolved by the
// provider's DNS — not replaced with 0.0.0.0.
func (r *NoopResolver) Resolve(ctx context.Context, name string) (context.Context, net.IP, error) {
	return ctx, nil, nil
}

// tcpAddrConn wraps a net.Conn and overrides LocalAddr/RemoteAddr to return
// *net.TCPAddr. This is required because the go-socks5 library's SendReply
// function type-asserts the dialed connection's LocalAddr() to *net.TCPAddr.
// If the assertion fails (e.g., yamux streams return *yamuxAddr), the library
// silently replaces RepSuccess with RepAddrTypeNotSupported (SOCKS5 code 8),
// causing curl to report "cannot complete SOCKS5 connection".
type tcpAddrConn struct {
	net.Conn
}

// LocalAddr returns 0.0.0.0:0 as *net.TCPAddr so that the go-socks5 library's
// SendReply can type-assert it to *net.TCPAddr and produce a correctly sized
// 10-byte SOCKS5 success reply ([VER REP RSV ATYP A1 A2 A3 A4 P1 P2]).
// Returning &net.TCPAddr{} (nil IP) caused a 6-byte reply which blocked curl
// while it waited for the 4 missing IPv4 address bytes from the proxied stream.
func (c *tcpAddrConn) LocalAddr() net.Addr  { return &net.TCPAddr{IP: net.IPv4zero} }
func (c *tcpAddrConn) RemoteAddr() net.Addr { return &net.TCPAddr{IP: net.IPv4zero} }

// CloseWrite half-closes the tunnel stream. go-socks5's Proxy calls it when
// the SOCKS client's side reaches EOF; a yamux stream's Close sends FIN and
// keeps reading, which is exactly a half-close (docs/PROTOCOL.md §6.5).
func (c *tcpAddrConn) CloseWrite() error { return c.Conn.Close() }

// TunnelDialer is a custom dialer for go-socks5.
// Each SOCKS5 CONNECT request opens a new yamux stream to the broker.
type TunnelDialer struct {
	sess   *yamux.Session
	logger *zap.Logger
}

// NewTunnelDialer creates a new TunnelDialer with the given yamux session and logger.
func NewTunnelDialer(sess *yamux.Session, logger *zap.Logger) *TunnelDialer {
	return &TunnelDialer{
		sess:   sess,
		logger: logger,
	}
}

// Dial opens a new yamux stream and writes the target address header.
// Called by go-socks5 for each CONNECT request.
// addr is "host:port" (may contain a domain name, not just IP).
//
// The header format is tunnelproto's; see docs/PROTOCOL.md.
func (d *TunnelDialer) Dial(ctx context.Context, network, addr string) (net.Conn, error) {
	header, err := tunnelproto.EncodeTarget(addr)
	if err != nil {
		return nil, fmt.Errorf("consumer: %w", err)
	}

	// Open a new yamux stream to the broker.
	stream, err := d.sess.Open()
	if err != nil {
		return nil, fmt.Errorf("consumer: failed to open yamux stream: %w", err)
	}

	if _, err := stream.Write(header); err != nil {
		stream.Close()
		return nil, fmt.Errorf("consumer: failed to write target address: %w", err)
	}

	d.logger.Debug("opened tunnel stream",
		zap.String("target", addr),
	)

	// Wrap the stream so LocalAddr()/RemoteAddr() return *net.TCPAddr.
	// The go-socks5 library's SendReply overwrites RepSuccess with
	// RepAddrTypeNotSupported if it cannot type-assert LocalAddr() to
	// *net.TCPAddr or *net.UDPAddr.
	return &tcpAddrConn{Conn: stream}, nil
}
