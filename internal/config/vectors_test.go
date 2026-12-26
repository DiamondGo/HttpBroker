package config

import (
	"bytes"
	"encoding/json"
	"flag"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"
	"time"
)

var updateVectors = flag.Bool("update-vectors", false, "regenerate docs/vectors/config.json from this implementation")

const repoRoot = "../.."

// ConfigVectors is the format of docs/vectors/config.json: how the Go
// programs read configuration files, for the Python and Rust ones to match.
type ConfigVectors struct {
	Description string        `json:"description"`
	Files       []ConfigFile  `json:"files"`
	Invalid     []InvalidFile `json:"invalid"`
}

// ConfigFile is a file and every key the Go program reads from it, with the
// zero value for keys the file leaves out.
type ConfigFile struct {
	Path   string         `json:"path"`
	Role   string         `json:"role"`
	Values map[string]any `json:"values"`
}

// InvalidFile is file content the Go program refuses to start with.
type InvalidFile struct {
	Name    string `json:"name"`
	Role    string `json:"role"`
	Content string `json:"content"`
}

func loadForRole(role, path string) (any, error) {
	switch role {
	case "broker":
		return LoadBrokerConfig(path)
	case "consumer":
		return LoadConsumerConfig(path)
	default:
		return LoadProviderConfig(path)
	}
}

// flatten turns a config struct into dotted mapstructure keys. Durations
// become seconds.
func flatten(prefix string, v reflect.Value, out map[string]any) {
	if v.Kind() == reflect.Pointer {
		v = v.Elem()
	}
	for i := 0; i < v.NumField(); i++ {
		f := v.Type().Field(i)
		key := f.Tag.Get("mapstructure")
		if prefix != "" {
			key = prefix + "." + key
		}
		fv := v.Field(i)
		switch {
		case f.Type == reflect.TypeOf(time.Duration(0)):
			out[key] = time.Duration(fv.Int()).Seconds()
		case fv.Kind() == reflect.Struct:
			flatten(key, fv, out)
		default:
			out[key] = fv.Interface()
		}
	}
}

func roleOf(path string) string {
	for _, r := range []string{"broker", "consumer", "provider"} {
		if strings.HasPrefix(filepath.Base(path), r) {
			return r
		}
	}
	return ""
}

func genConfigVectors(t *testing.T) ConfigVectors {
	var paths []string
	for _, pattern := range []string{"configs/*.yaml", "docs/vectors/config/*.yaml"} {
		m, err := filepath.Glob(filepath.Join(repoRoot, pattern))
		if err != nil {
			t.Fatal(err)
		}
		paths = append(paths, m...)
	}
	sort.Strings(paths)
	f := ConfigVectors{
		Description: "How the Go programs read configuration files. 'files' lists each file and every key " +
			"read from it (dotted paths; durations in seconds; keys the file omits have the zero value). " +
			"'invalid' is content they refuse to start with.",
	}
	for _, p := range paths {
		role := roleOf(p)
		cfg, err := loadForRole(role, p)
		if err != nil {
			t.Fatalf("%s: %v", p, err)
		}
		values := map[string]any{}
		flatten("", reflect.ValueOf(cfg), values)
		rel, _ := filepath.Rel(repoRoot, p)
		f.Files = append(f.Files, ConfigFile{Path: filepath.ToSlash(rel), Role: role, Values: values})
	}
	f.Invalid = []InvalidFile{
		{"malformed_yaml", "broker", "server: [not valid yaml\n"},
		{"bad_duration", "broker", "tunnel:\n  poll_timeout: fast\n"},
		{"bad_client_duration", "consumer", "transport:\n  retry_backoff: \"5 seconds\"\n"},
		{"bad_bool", "provider", "provider:\n  scrub_headers: maybe\n"},
		{"section_not_a_map", "consumer", "broker: http://x\n"},
	}
	for _, c := range f.Invalid {
		path := filepath.Join(t.TempDir(), c.Role+".yaml")
		if err := os.WriteFile(path, []byte(c.Content), 0o644); err != nil {
			t.Fatal(err)
		}
		if _, err := loadForRole(c.Role, path); err == nil {
			t.Fatalf("invalid case %s loaded without error", c.Name)
		}
	}
	return f
}

// TestConfigVectors keeps docs/vectors/config.json in step with this loader
// (go test ./internal/config -update-vectors regenerates it).
func TestConfigVectors(t *testing.T) {
	got := genConfigVectors(t)
	path := filepath.Join(repoRoot, "docs", "vectors", "config.json")
	b, err := json.MarshalIndent(got, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	b = append(b, '\n')
	if *updateVectors {
		if err := os.WriteFile(path, b, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	want, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(b, want) {
		t.Fatal("docs/vectors/config.json is stale; run go test ./internal/config -update-vectors")
	}
}
