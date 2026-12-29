// invariant-schema compiles protobuf descriptors into Invariant's canonical
// data-schema bundle and renders that bundle for storage systems.
package main

import (
	"bytes"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/jim-technologies/invariantprotocol/go/data"
	invariantarrow "github.com/jim-technologies/invariantprotocol/go/data/arrow"
	"github.com/jim-technologies/invariantprotocol/go/data/clickhouse"
	"github.com/jim-technologies/invariantprotocol/go/data/iceberg"
	"github.com/jim-technologies/invariantprotocol/go/data/parquet"
	"github.com/jim-technologies/invariantprotocol/go/data/postgres"
	"github.com/jim-technologies/invariantprotocol/go/data/sqlite"
	datav1 "github.com/jim-technologies/invariantprotocol/go/gen/invariant/data/v1"
)

func main() {
	if err := run(os.Args[1:], os.Stdout, os.Stderr); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return
		}
		fmt.Fprintf(os.Stderr, "invariant-schema: %v\n", err)
		os.Exit(1)
	}
}

func run(args []string, stdout, stderr io.Writer) error {
	if len(args) == 0 {
		return errors.New("command required: compile, migrate, arrow, parquet, iceberg, clickhouse, clickhouse-iceberg, postgres, or sqlite")
	}

	switch args[0] {
	case "compile":
		return runCompile(args[1:], stderr)
	case "migrate":
		return runMigrate(args[1:], stderr)
	case "arrow", "parquet", "iceberg", "clickhouse", "clickhouse-iceberg", "postgres", "sqlite":
		return runRender(args[0], args[1:], stdout, stderr)
	case "help", "-h", "--help":
		writeUsage(stdout)
		return nil
	default:
		return fmt.Errorf(
			"unknown command %q; expected compile, migrate, arrow, parquet, iceberg, clickhouse, clickhouse-iceberg, postgres, or sqlite",
			args[0],
		)
	}
}

func writeUsage(w io.Writer) {
	fmt.Fprintln(w, "usage:")
	fmt.Fprintln(w, "  invariant-schema compile --descriptor FILE [--message FULL_NAME ...] --output FILE")
	fmt.Fprintln(w, "    Without --message, messages marked (invariant.data.v1.dataset) are compiled.")
	fmt.Fprintln(w, "  invariant-schema migrate --bundle FILE --output FILE")
	fmt.Fprintln(w, "    Upgrade the supported historical SchemaBundle while retaining identities and tombstones.")
	fmt.Fprintln(w, "  invariant-schema arrow|parquet|iceberg|clickhouse|clickhouse-iceberg|postgres|sqlite --bundle FILE [--message FULL_NAME] [--iceberg-format-version 2|3] [--output FILE|-]")
	fmt.Fprintln(w, "    PostgreSQL and SQLite render every dataset when --message is omitted; other targets require one dataset.")
	fmt.Fprintln(w, "    Iceberg and clickhouse-iceberg default to --iceberg-format-version=3; pass 2 for Iceberg v2 (timestamptz microseconds, no v3 column defaults).")
	fmt.Fprintln(w, "    Arrow emits schema-only IPC; Lance/LanceDB consume that schema and Python arrow_table()/arrow_record_batch_reader() through their SDK.")
}

type messageFlags []string

func (f *messageFlags) String() string { return strings.Join(*f, ",") }

func (f *messageFlags) Set(value string) error {
	if value == "" {
		return errors.New("message name must not be empty")
	}
	*f = append(*f, value)
	return nil
}

func runCompile(args []string, stderr io.Writer) error {
	flags := flag.NewFlagSet("compile", flag.ContinueOnError)
	flags.SetOutput(stderr)
	var descriptorPath, outputPath string
	var messages messageFlags
	flags.StringVar(&descriptorPath, "descriptor", "", "FileDescriptorSet input")
	flags.Var(&messages, "message", "fully-qualified root message name (repeatable)")
	flags.StringVar(&outputPath, "output", "", "SchemaBundle output")
	if err := flags.Parse(args); err != nil {
		return err
	}
	if flags.NArg() != 0 {
		return fmt.Errorf("compile: unexpected positional arguments: %s", strings.Join(flags.Args(), " "))
	}
	if descriptorPath == "" {
		return errors.New("compile: --descriptor is required")
	}
	if outputPath == "" {
		return errors.New("compile: --output is required")
	}
	if outputPath == "-" {
		return errors.New("compile: --output must be a file so schema identity history can be retained")
	}

	slices.Sort(messages)
	for index := 1; index < len(messages); index++ {
		if messages[index] == messages[index-1] {
			return fmt.Errorf("compile: duplicate --message %q", messages[index])
		}
	}

	descriptor, err := os.ReadFile(descriptorPath)
	if err != nil {
		return fmt.Errorf("compile: read descriptor %q: %w", descriptorPath, err)
	}

	previous, err := loadPreviousBundle(outputPath)
	if err != nil {
		return err
	}
	bundle, err := data.CompileDescriptorBytes(descriptor, messages, previous)
	if err != nil {
		return err
	}
	encoded, err := data.MarshalSchemaBundle(bundle)
	if err != nil {
		return fmt.Errorf("compile: marshal schema bundle: %w", err)
	}
	if err := writeFileAtomically(outputPath, encoded); err != nil {
		return fmt.Errorf("compile: write schema bundle %q: %w", outputPath, err)
	}
	return nil
}

func loadPreviousBundle(path string) (*datav1.SchemaBundle, error) {
	encoded, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, fmt.Errorf("compile: read previous schema bundle %q: %w", path, err)
	}
	previous, err := data.ParseSchemaBundle(encoded)
	if err != nil {
		return nil, fmt.Errorf("compile: parse previous schema bundle %q: %w", path, err)
	}
	return previous, nil
}

func runMigrate(args []string, stderr io.Writer) error {
	flags := flag.NewFlagSet("migrate", flag.ContinueOnError)
	flags.SetOutput(stderr)
	var bundlePath, outputPath string
	flags.StringVar(&bundlePath, "bundle", "", "historical SchemaBundle input")
	flags.StringVar(&outputPath, "output", "", "migrated SchemaBundle output")
	if err := flags.Parse(args); err != nil {
		return err
	}
	if flags.NArg() != 0 {
		return fmt.Errorf("migrate: unexpected positional arguments: %s", strings.Join(flags.Args(), " "))
	}
	if bundlePath == "" {
		return errors.New("migrate: --bundle is required")
	}
	if outputPath == "" || outputPath == "-" {
		return errors.New("migrate: --output must be a file")
	}
	encoded, err := os.ReadFile(bundlePath)
	if err != nil {
		return fmt.Errorf("migrate: read schema bundle %q: %w", bundlePath, err)
	}
	bundle, err := data.ParseSchemaBundle(encoded)
	if err != nil {
		return fmt.Errorf("migrate: %w", err)
	}
	migrated, err := data.MarshalSchemaBundle(bundle)
	if err != nil {
		return fmt.Errorf("migrate: marshal schema bundle: %w", err)
	}
	if err := writeFileAtomically(outputPath, migrated); err != nil {
		return fmt.Errorf("migrate: write schema bundle %q: %w", outputPath, err)
	}
	return nil
}

func runRender(target string, args []string, stdout, stderr io.Writer) error {
	flags := flag.NewFlagSet(target, flag.ContinueOnError)
	flags.SetOutput(stderr)
	var bundlePath, messageName, outputPath string
	icebergFormatVersion := int(iceberg.FormatV3)
	flags.StringVar(&bundlePath, "bundle", "", "SchemaBundle input")
	flags.StringVar(&messageName, "message", "", "fully-qualified source message name")
	flags.StringVar(&outputPath, "output", "-", "artifact output file, or - for stdout")
	if target == "iceberg" || target == "clickhouse-iceberg" {
		flags.IntVar(&icebergFormatVersion, "iceberg-format-version", int(iceberg.FormatV3), "Apache Iceberg format version (2 or 3)")
	}
	if err := flags.Parse(args); err != nil {
		return err
	}
	if flags.NArg() != 0 {
		return fmt.Errorf("%s: unexpected positional arguments: %s", target, strings.Join(flags.Args(), " "))
	}
	if bundlePath == "" {
		return fmt.Errorf("%s: --bundle is required", target)
	}
	if outputPath == "" {
		return fmt.Errorf("%s: --output must not be empty", target)
	}

	bundle, err := readBundle(bundlePath)
	if err != nil {
		return fmt.Errorf("%s: %w", target, err)
	}

	opts := renderOptions{
		iceberg: iceberg.Options{FormatVersion: iceberg.FormatVersion(icebergFormatVersion)},
	}
	var artifact []byte
	if (target == "postgres" || target == "sqlite") && messageName == "" {
		artifact, err = renderSQLBundle(target, bundle, stderr)
		if err != nil {
			return err
		}
	} else {
		dataset, err := selectDataset(bundle, messageName)
		if err != nil {
			return fmt.Errorf("%s: %w", target, err)
		}
		var diagnostics []*datav1.MappingDiagnostic
		artifact, diagnostics, err = render(target, dataset, opts)
		writeDiagnostics(stderr, target, diagnostics)
		if err != nil {
			return err
		}
	}
	if outputPath == "-" {
		if _, err := stdout.Write(artifact); err != nil {
			return fmt.Errorf("%s: write stdout: %w", target, err)
		}
		return nil
	}
	if err := writeFileAtomically(outputPath, artifact); err != nil {
		return fmt.Errorf("%s: write artifact %q: %w", target, outputPath, err)
	}
	return nil
}

func renderSQLBundle(target string, bundle *datav1.SchemaBundle, stderr io.Writer) ([]byte, error) {
	datasets := slices.Clone(bundle.GetDatasets())
	if len(datasets) == 0 {
		return nil, fmt.Errorf("%s: bundle contains no datasets", target)
	}
	slices.SortFunc(datasets, func(left, right *datav1.DatasetSchema) int {
		if bySource := strings.Compare(left.GetSourceMessage(), right.GetSourceMessage()); bySource != 0 {
			return bySource
		}
		return strings.Compare(left.GetName(), right.GetName())
	})

	var output bytes.Buffer
	seen := map[string]bool{}
	for index, dataset := range datasets {
		if target == "sqlite" {
			name := strings.Map(func(r rune) rune {
				if r >= 'A' && r <= 'Z' {
					return r + ('a' - 'A')
				}
				return r
			}, dataset.GetName())
			if seen[name] {
				return nil, fmt.Errorf("sqlite: case-insensitive table collision %q", dataset.GetName())
			}
			seen[name] = true
		}
		artifact, diagnostics, err := render(target, dataset, renderOptions{})
		writeDiagnostics(stderr, target, diagnostics)
		if err != nil {
			return nil, err
		}
		if index > 0 {
			output.WriteByte('\n')
		}
		output.Write(artifact)
	}
	return output.Bytes(), nil
}

func readBundle(path string) (*datav1.SchemaBundle, error) {
	encoded, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read schema bundle %q: %w", path, err)
	}
	bundle, err := data.ParseSchemaBundle(encoded)
	if err != nil {
		return nil, fmt.Errorf("parse schema bundle %q: %w", path, err)
	}
	return bundle, nil
}

func selectDataset(bundle *datav1.SchemaBundle, messageName string) (*datav1.DatasetSchema, error) {
	if messageName == "" {
		switch len(bundle.GetDatasets()) {
		case 0:
			return nil, errors.New("bundle contains no datasets")
		case 1:
			return bundle.GetDatasets()[0], nil
		default:
			return nil, fmt.Errorf("--message is required because bundle contains %d datasets", len(bundle.GetDatasets()))
		}
	}

	var selected *datav1.DatasetSchema
	for _, dataset := range bundle.GetDatasets() {
		if dataset != nil && dataset.GetSourceMessage() == messageName {
			if selected != nil {
				return nil, fmt.Errorf("bundle contains duplicate dataset %q", messageName)
			}
			selected = dataset
		}
	}
	if selected == nil {
		return nil, fmt.Errorf("bundle does not contain message %q", messageName)
	}
	return selected, nil
}

type renderOptions struct {
	iceberg iceberg.Options
}

func render(target string, dataset *datav1.DatasetSchema, opts renderOptions) ([]byte, []*datav1.MappingDiagnostic, error) {
	switch target {
	case "arrow":
		schema, diagnostics, err := invariantarrow.Schema(dataset)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("arrow: render message %q: %w", dataset.GetSourceMessage(), err)
		}
		var output bytes.Buffer
		if err := invariantarrow.WriteIPC(&output, schema); err != nil {
			return nil, diagnostics, fmt.Errorf("arrow: write IPC stream for message %q: %w", dataset.GetSourceMessage(), err)
		}
		return output.Bytes(), diagnostics, nil
	case "parquet":
		schema, diagnostics, err := parquet.Schema(dataset)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("parquet: render message %q: %w", dataset.GetSourceMessage(), err)
		}
		return withFinalNewline([]byte(schema.String())), diagnostics, nil
	case "iceberg":
		schema, diagnostics, err := iceberg.SchemaWithOptions(dataset, opts.iceberg)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("iceberg: render message %q: %w", dataset.GetSourceMessage(), err)
		}
		encoded, err := iceberg.JSONWithDescription(schema, dataset.GetDescription())
		if err != nil {
			return nil, diagnostics, fmt.Errorf("iceberg: encode message %q: %w", dataset.GetSourceMessage(), err)
		}
		return withFinalNewline(encoded), diagnostics, nil
	case "clickhouse":
		schema, diagnostics, err := clickhouse.Schema(dataset)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("clickhouse: render message %q: %w", dataset.GetSourceMessage(), err)
		}
		fragment := "(\n" + schema.ColumnDeclarations() + "\n)"
		return withFinalNewline([]byte(fragment)), diagnostics, nil
	case "clickhouse-iceberg":
		projection, diagnostics, err := clickhouse.ProjectToIcebergWithOptions(dataset, opts.iceberg)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("clickhouse-iceberg: project message %q: %w", dataset.GetSourceMessage(), err)
		}
		encoded, err := clickhouse.ProjectionJSON(projection)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("clickhouse-iceberg: encode message %q: %w", dataset.GetSourceMessage(), err)
		}
		return withFinalNewline(encoded), diagnostics, nil
	case "postgres":
		ddl, diagnostics, err := postgres.DDL(dataset)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("postgres: render message %q: %w", dataset.GetSourceMessage(), err)
		}
		return withFinalNewline([]byte(ddl)), diagnostics, nil
	case "sqlite":
		ddl, diagnostics, err := sqlite.DDL(dataset)
		if err != nil {
			return nil, diagnostics, fmt.Errorf("sqlite: render message %q: %w", dataset.GetSourceMessage(), err)
		}
		return withFinalNewline([]byte(ddl)), diagnostics, nil
	default:
		return nil, nil, fmt.Errorf("unsupported render target %q", target)
	}
}

func writeDiagnostics(w io.Writer, target string, diagnostics []*datav1.MappingDiagnostic) {
	for _, diagnostic := range diagnostics {
		if diagnostic == nil {
			continue
		}
		fmt.Fprintf(w, "%s: %s: %s: %s\n", target, diagnostic.GetCompatibility(), diagnostic.GetFieldPath(), diagnostic.GetMessage())
	}
}

func withFinalNewline(data []byte) []byte {
	if len(data) == 0 || data[len(data)-1] != '\n' {
		return append(data, '\n')
	}
	return data
}

func writeFileAtomically(path string, data []byte) error {
	directory := filepath.Dir(path)
	mode := os.FileMode(0o644)
	if info, err := os.Stat(path); err == nil {
		mode = info.Mode().Perm()
	} else if !errors.Is(err, os.ErrNotExist) {
		return err
	}

	temporary, err := os.CreateTemp(directory, "."+filepath.Base(path)+".*.tmp")
	if err != nil {
		return err
	}
	temporaryPath := temporary.Name()
	defer os.Remove(temporaryPath)

	if err := temporary.Chmod(mode); err != nil {
		temporary.Close()
		return err
	}
	if _, err := temporary.Write(data); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Sync(); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Close(); err != nil {
		return err
	}
	return os.Rename(temporaryPath, path)
}
