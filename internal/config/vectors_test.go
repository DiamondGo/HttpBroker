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
	"strconv"
	"testing"
	"time"

	"go.yaml.in/yaml/v3"
)

var updateVectors = flag.Bool("update-vectors", false, "regenerate docs/vectors/config.json from this implementation")

const repoRoot = "../.."

// ConfigVectors is the format of docs/vectors/config.json: how the Go
// programs read configuration files, for the Python and Rust ones to match.
type ConfigVectors struct {
	Description string        `json:"description"`
	Files       []ConfigFile  `json:"files"`
	Invalid     []InvalidFile `json:"invalid"`
	Scalars     []Scalar      `json:"scalars"`
}

// Scalar is how the YAML library viper uses decodes a plain scalar.
type Scalar struct {
	Plain string `json:"plain"`
	// Type is null, bool, int, uint, float, string or timestamp.
	Type string `json:"type"`
	// Value is the decoded value as text (floats as strconv.FormatFloat(f, 'f', -1, 64)).
	Value string `json:"value"`
}

// plainScalars are scalars YAML libraries read differently.
var plainScalars = []string{
	"~", "null", "Null", "NULL", "true", "True", "TRUE", "false", "yes", "no", "on", "off", "y", "n",
	"0", "-0", "+12", "0755", "089", "0o17", "0O17", "0x1F", "0X1f", "0x_1F", "0b101", "-0b11", "0x", "0o", "0b",
	"1_000", "1__0", "_1", "1_", "9223372036854775807", "9223372036854775808", "-9223372036854775808",
	"-9223372036854775809", "18446744073709551615", "18446744073709551616",
	"1.5", "1.", "-.5", ".5", ".1_5", "._5", ".5e3", "1e3", "1E-7", "1e400", "1e", "+1.5e+2", "1.5.5",
	".inf", "-.Inf", "+.INF", ".nan", ".NaN", "inf", "nan",
	"1:30", "1:30:00", "2001-12-14", "0000-01-01", "2000-2-29", "2001-2-29", "2001-13-45",
	"2001-12-14T21:59:43.10-05:00", "2001-12-14t1:2:3Z", "2001-12-14 21:59:43.1", "2001-12-14T25:00:00Z",
	"2001-12-14 1:2:3Z", "2001-12-14T21:59:43", "20011214", "5s", "abc", "<<",
}

func describeScalar(t *testing.T, plain string) Scalar {
	var doc map[string]any
	if err := yaml.Unmarshal([]byte("v: "+plain+"\n"), &doc); err != nil {
		t.Fatalf("%q: %v", plain, err)
	}
	sc := Scalar{Plain: plain}
	switch v := doc["v"].(type) {
	case nil:
		sc.Type = "null"
	case bool:
		sc.Type, sc.Value = "bool", strconv.FormatBool(v)
	case int:
		sc.Type, sc.Value = "int", strconv.Itoa(v)
	case uint64:
		sc.Type, sc.Value = "uint", strconv.FormatUint(v, 10)
	case float64:
		sc.Type, sc.Value = "float", strconv.FormatFloat(v, 'f', -1, 64)
	case string:
		sc.Type, sc.Value = "string", v
	case time.Time:
		sc.Type = "timestamp"
	default:
		t.Fatalf("%q decodes to %T", plain, v)
	}
	return sc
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
			"'invalid' is content they refuse to start with. 'scalars' is how plain YAML scalars are decoded.",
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
		{"value_is_a_map", "consumer", "broker:\n  url:\n    a: 1\n"},
		{"value_is_a_list", "broker", "server:\n  listen: [a]\n"},
		{"duplicate_key", "broker", "server:\n  listen: a\n  listen: b\n"},
		{"recursive_alias", "broker", "a: &x\n  b: *x\n"},
		{"bool_yes", "broker", "server:\n  status_endpoint_enabled: yes\n"},
		{"bool_on", "provider", "provider:\n  scrub_headers: on\n"},
		{"timestamp", "broker", "server:\n  listen: 2001-12-14\n"},
		{"duration_overflow", "broker", "tunnel:\n  poll_timeout: 2562048h\n"},
		{"duration_digits_overflow", "consumer", "transport:\n  retry_backoff: 99999999999999999999999ns\n"},
		{"duration_empty", "broker", "tunnel:\n  poll_timeout: \"\"\n"},
		{"duration_quoted_number", "broker", "tunnel:\n  poll_timeout: \"3000000000\"\n"},
		{"int_quoted_float", "broker", "tunnel:\n  poll_buffer_size: \"2.5\"\n"},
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
	for _, p := range plainScalars {
		f.Scalars = append(f.Scalars, describeScalar(t, p))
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
