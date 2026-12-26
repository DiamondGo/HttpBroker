package tunnelproto

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/DiamondGo/pollmux"
)

var updateVectors = flag.Bool("update-vectors", false, "regenerate docs/vectors from this implementation")

// VectorsDir is where the normative vectors live, relative to this package.
const VectorsDir = "../../docs/vectors"

// StreamHeaderFile is the format of stream_header.json.
type StreamHeaderFile struct {
	Description string             `json:"description"`
	Spec        string             `json:"spec"`
	Encode      []HeaderEncodeCase `json:"encode"`
	Decode      []HeaderDecodeCase `json:"decode"`
}

// HeaderEncodeCase is a target and its header, or the refusal to encode it.
type HeaderEncodeCase struct {
	Name   string `json:"name"`
	Target string `json:"target"`
	Hex    string `json:"hex,omitempty"`
	Error  bool   `json:"error,omitempty"`
}

// HeaderDecodeCase is the start of a stream: the target a reader must
// decode, and the bytes it must leave unread for the payload.
type HeaderDecodeCase struct {
	Name         string `json:"name"`
	Hex          string `json:"hex"`
	Target       string `json:"target,omitempty"`
	RemainingHex string `json:"remaining_hex,omitempty"`
	Error        bool   `json:"error,omitempty"`
}

// ConnectMetaFile is the format of connect_meta.json.
type ConnectMetaFile struct {
	Description string            `json:"description"`
	Spec        string            `json:"spec"`
	Cases       []ConnectMetaCase `json:"cases"`
}

// ConnectMetaCase is a connect meta and the status the broker answers.
type ConnectMetaCase struct {
	Name   string            `json:"name"`
	Meta   map[string]string `json:"meta"`
	Status int               `json:"status"`
}

// LoadVectors decodes a vector file, regenerating it first when
// -update-vectors is set and gen is non-nil.
func LoadVectors(t *testing.T, dir, name string, v any, gen func() any) {
	t.Helper()
	path := filepath.Join(dir, name)
	if *updateVectors && gen != nil {
		b, err := json.MarshalIndent(gen(), "", "  ")
		if err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, append(b, '\n'), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	dec := json.NewDecoder(bytes.NewReader(b))
	dec.DisallowUnknownFields()
	if err := dec.Decode(v); err != nil {
		t.Fatalf("%s: %v", name, err)
	}
}

func genStreamHeader() any {
	f := StreamHeaderFile{
		Description: "Target header: one length byte, then the host:port bytes. " +
			"'encode' gives a target and its exact header, or error when a sender must refuse it. " +
			"'decode' gives the first bytes of a stream; a reader yields target and leaves remaining_hex unread, " +
			"or reports an error when the stream ends inside the header.",
		Spec: "docs/PROTOCOL.md §6.1",
	}
	for _, c := range []struct{ name, target string }{
		{"domain", "example.com:443"},
		{"ipv4", "192.0.2.1:80"},
		{"ipv6", "[2001:db8::1]:8443"},
		{"localhost", "localhost:22"},
		{"empty", ""},
		{"max_length", strings.Repeat("a", 250) + ":1234"},
		{"too_long", strings.Repeat("a", 251) + ":1234"},
	} {
		ec := HeaderEncodeCase{Name: c.name, Target: c.target}
		if h, err := EncodeTarget(c.target); err != nil {
			ec.Error = true
		} else {
			ec.Hex = hex.EncodeToString(h)
		}
		f.Encode = append(f.Encode, ec)
	}
	for _, c := range []struct {
		name string
		raw  []byte
	}{
		{"header_only", append([]byte{15}, "example.com:443"...)},
		{"header_then_payload", append(append([]byte{12}, "192.0.2.1:80"...), "GET / HTTP/1.1\r\n"...)},
		{"empty_target_then_payload", []byte{0, 'x'}},
		{"no_bytes", nil},
		{"truncated_address", append([]byte{15}, "example"...)},
	} {
		dc := HeaderDecodeCase{Name: c.name, Hex: hex.EncodeToString(c.raw)}
		r := bytes.NewReader(c.raw)
		if target, err := ReadTarget(r); err != nil {
			dc.Error = true
		} else {
			rest := make([]byte, r.Len())
			r.Read(rest)
			dc.Target, dc.RemainingHex = target, hex.EncodeToString(rest)
		}
		f.Decode = append(f.Decode, dc)
	}
	return f
}

func genConnectMeta() any {
	f := ConnectMetaFile{
		Description: "Connect meta validation by the broker. 'meta' is the connect request's meta object " +
			"(null: omitted); 'status' is the connect response status with authentication disabled. " +
			"Each accepted provider case uses its own endpoint, so cases can run against one broker.",
		Spec: "docs/PROTOCOL.md §3",
	}
	for _, c := range []struct {
		name string
		meta map[string]string
	}{
		{"consumer", Meta(RoleConsumer, "ep1")},
		{"provider", Meta(RoleProvider, "ep1")},
		{"extra_keys_ignored", map[string]string{MetaRole: RoleConsumer, MetaEndpoint: "ep1", "client": "x"}},
		{"endpoint_max_length", Meta(RoleConsumer, strings.Repeat("e", MaxEndpointNameLen))},
		{"endpoint_too_long", Meta(RoleConsumer, strings.Repeat("e", MaxEndpointNameLen+1))},
		{"meta_omitted", nil},
		{"meta_empty", map[string]string{}},
		{"role_missing", map[string]string{MetaEndpoint: "ep1"}},
		{"endpoint_missing", map[string]string{MetaRole: RoleProvider}},
		{"endpoint_empty", Meta(RoleConsumer, "")},
		{"role_unknown", Meta("admin", "ep1")},
		{"role_wrong_case", Meta("Consumer", "ep1")},
		{"provider_id", map[string]string{MetaRole: RoleProvider, MetaEndpoint: "ep2",
			MetaProviderID: "0123456789abcdef0123456789abcdef"}},
		{"provider_id_max_length", map[string]string{MetaRole: RoleProvider, MetaEndpoint: "ep3",
			MetaProviderID: strings.Repeat("p", MaxProviderIDLen)}},
		{"provider_id_too_long", map[string]string{MetaRole: RoleProvider, MetaEndpoint: "ep1",
			MetaProviderID: strings.Repeat("p", MaxProviderIDLen+1)}},
		{"provider_id_ignored_for_consumer", map[string]string{MetaRole: RoleConsumer, MetaEndpoint: "ep1",
			MetaProviderID: strings.Repeat("p", MaxProviderIDLen+1)}},
	} {
		status := 200
		if _, _, err := ValidateMeta(c.meta); err != nil {
			var se *pollmux.StatusError
			if !errors.As(err, &se) {
				panic(err)
			}
			status = se.Status
		}
		f.Cases = append(f.Cases, ConnectMetaCase{Name: c.name, Meta: c.meta, Status: status})
	}
	return f
}

func TestVectorsStreamHeader(t *testing.T) {
	var f StreamHeaderFile
	LoadVectors(t, VectorsDir, "stream_header.json", &f, genStreamHeader)
	for _, c := range f.Encode {
		t.Run("encode/"+c.Name, func(t *testing.T) {
			var buf bytes.Buffer
			err := WriteTarget(&buf, c.Target)
			if c.Error {
				if !errors.Is(err, ErrTargetTooLong) || buf.Len() != 0 {
					t.Fatalf("WriteTarget = %v, wrote %d bytes; want refusal", err, buf.Len())
				}
				return
			}
			if err != nil || hex.EncodeToString(buf.Bytes()) != c.Hex {
				t.Fatalf("WriteTarget = %x, %v; want %s", buf.Bytes(), err, c.Hex)
			}
		})
	}
	for _, c := range f.Decode {
		t.Run("decode/"+c.Name, func(t *testing.T) {
			raw, _ := hex.DecodeString(c.Hex)
			r := bytes.NewReader(raw)
			target, err := ReadTarget(r)
			if c.Error {
				if err == nil {
					t.Fatalf("ReadTarget = %q, want error", target)
				}
				return
			}
			rest := make([]byte, r.Len())
			r.Read(rest)
			if err != nil || target != c.Target || hex.EncodeToString(rest) != c.RemainingHex {
				t.Fatalf("ReadTarget = %q, %v, rest %x", target, err, rest)
			}
		})
	}
}

func TestVectorsConnectMeta(t *testing.T) {
	var f ConnectMetaFile
	LoadVectors(t, VectorsDir, "connect_meta.json", &f, genConnectMeta)
	for _, c := range f.Cases {
		t.Run(c.Name, func(t *testing.T) {
			role, endpoint, err := ValidateMeta(c.Meta)
			if c.Status == 200 {
				if err != nil || role != c.Meta[MetaRole] || endpoint != c.Meta[MetaEndpoint] {
					t.Fatalf("ValidateMeta = %q %q %v", role, endpoint, err)
				}
				return
			}
			var se *pollmux.StatusError
			if !errors.As(err, &se) || se.Status != c.Status {
				t.Fatalf("ValidateMeta error = %v, want status %d", err, c.Status)
			}
		})
	}
}
