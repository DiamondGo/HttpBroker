// Package tunnelproto is HttpBroker's application protocol on top of pollmux,
// as specified in docs/PROTOCOL.md: the connect meta that names a session's
// role and endpoint, and the target header that starts every tunnel stream.
//
// The broker, consumer and provider all encode and decode through this
// package, so the wire format lives in one place.
package tunnelproto

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/http"

	"github.com/DiamondGo/pollmux"
)

// Connect meta keys and the roles a session may declare.
const (
	MetaRole       = "role"
	MetaEndpoint   = "endpoint"
	MetaProviderID = "provider_id"

	RoleConsumer = "consumer"
	RoleProvider = "provider"
)

// MaxEndpointNameLen is the longest endpoint name, in bytes, the broker
// accepts.
const MaxEndpointNameLen = 128

// MaxProviderIDLen is the longest provider_id, in bytes, the broker accepts.
const MaxProviderIDLen = 64

// MaxTargetLen is the longest target address, in bytes, a stream header can
// carry: its length prefix is one byte.
const MaxTargetLen = 255

// ErrTargetTooLong is returned when encoding a target longer than
// MaxTargetLen.
var ErrTargetTooLong = errors.New("tunnelproto: target address too long")

// Meta returns the connect meta a client with the given role declares.
func Meta(role, endpoint string) map[string]string {
	return map[string]string{MetaRole: role, MetaEndpoint: endpoint}
}

// NewProviderID returns a random provider_id. A provider draws one per
// process and sends it on every connect, so the broker can tell its own
// reconnect from a second provider for the same endpoint.
func NewProviderID() string {
	b := make([]byte, 16)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

// ValidateMeta checks the connect meta the broker requires and returns the
// declared role and endpoint. Its error carries status 400.
func ValidateMeta(meta map[string]string) (role, endpoint string, err error) {
	role, endpoint = meta[MetaRole], meta[MetaEndpoint]
	if role == "" || endpoint == "" {
		return "", "", pollmux.StatusErrorf(http.StatusBadRequest,
			"meta must carry both role and endpoint")
	}
	if role != RoleConsumer && role != RoleProvider {
		return "", "", pollmux.StatusErrorf(http.StatusBadRequest,
			"role must be 'consumer' or 'provider', got %q", role)
	}
	if len(endpoint) > MaxEndpointNameLen {
		return "", "", pollmux.StatusErrorf(http.StatusBadRequest,
			"endpoint name too long (%d bytes, max %d)",
			len(endpoint), MaxEndpointNameLen)
	}
	if role == RoleProvider && len(meta[MetaProviderID]) > MaxProviderIDLen {
		return "", "", pollmux.StatusErrorf(http.StatusBadRequest,
			"provider_id too long (%d bytes, max %d)",
			len(meta[MetaProviderID]), MaxProviderIDLen)
	}
	return role, endpoint, nil
}

// EncodeTarget returns the stream header for target: one length byte
// followed by the address bytes.
func EncodeTarget(target string) ([]byte, error) {
	if len(target) > MaxTargetLen {
		return nil, fmt.Errorf("%w (%d bytes, max %d): %s",
			ErrTargetTooLong, len(target), MaxTargetLen, target)
	}
	header := make([]byte, 1+len(target))
	header[0] = byte(len(target))
	copy(header[1:], target)
	return header, nil
}

// WriteTarget writes the stream header for target in a single Write.
func WriteTarget(w io.Writer, target string) error {
	header, err := EncodeTarget(target)
	if err != nil {
		return err
	}
	_, err = w.Write(header)
	return err
}

// ReadTarget reads a stream header and returns its target address. It reads
// exactly the header, leaving the stream's payload unread.
func ReadTarget(r io.Reader) (string, error) {
	var n [1]byte
	if _, err := io.ReadFull(r, n[:]); err != nil {
		return "", fmt.Errorf("tunnelproto: reading target length: %w", err)
	}
	target := make([]byte, n[0])
	if _, err := io.ReadFull(r, target); err != nil {
		return "", fmt.Errorf("tunnelproto: reading target address: %w", err)
	}
	return string(target), nil
}
