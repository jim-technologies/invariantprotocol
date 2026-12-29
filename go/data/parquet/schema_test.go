package parquet

import (
	"bytes"
	"testing"

	parquetlib "github.com/apache/arrow-go/v18/parquet"
	"github.com/apache/arrow-go/v18/parquet/file"
	"github.com/apache/arrow-go/v18/parquet/pqarrow"
	parquetschema "github.com/apache/arrow-go/v18/parquet/schema"
	"github.com/jim-technologies/invariantprotocol/go/data"
	invariantarrow "github.com/jim-technologies/invariantprotocol/go/data/arrow"
	datav1 "github.com/jim-technologies/invariantprotocol/go/gen/invariant/data/v1"
	greetpb "github.com/jim-technologies/invariantprotocol/go/tests/gen"
	"github.com/stretchr/testify/require"
)

func TestSchemaFieldIDsAndEmptyFileRoundTrip(t *testing.T) {
	dataset, err := data.CompileMessage((&greetpb.CanonicalRecord{}).ProtoReflect().Descriptor(), nil)
	require.NoError(t, err)

	mapped, diagnostics, err := Schema(dataset)
	require.NoError(t, err)
	require.Equal(t, dataset.GetName(), mapped.Root().Name())
	require.Positive(t, mapped.NumColumns())
	require.Greater(t, len(diagnostics), len(dataset.GetFields()))
	require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS, diagnostic(t, diagnostics, "state").GetCompatibility())
	for _, path := range []string{"choice_count", "choice_name"} {
		oneofDiagnostic := diagnostic(t, diagnostics, path)
		require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED, oneofDiagnostic.GetCompatibility())
		require.Contains(t, oneofDiagnostic.GetMessage(), "does not enforce mutual exclusivity")
	}

	uint64Field := datasetField(t, dataset, "uint64_value")
	require.Equal(t, uint64Field.GetStableId(), mapped.Root().Field(mapped.Root().FieldIndexByName("uint64_value")).FieldID())

	nestedField := datasetField(t, dataset, "nested")
	nestedNode := mapped.Root().Field(mapped.Root().FieldIndexByName("nested")).(*parquetschema.GroupNode)
	require.Equal(t, nestedField.GetStableId(), nestedNode.FieldID())
	require.Equal(t,
		nestedField.GetType().GetStruct().GetFields()[0].GetStableId(),
		nestedNode.Field(0).FieldID(),
	)

	labelsField := datasetField(t, dataset, "labels")
	labelsNode := mapped.Root().Field(mapped.Root().FieldIndexByName("labels")).(*parquetschema.GroupNode)
	labelsElement := labelsNode.Field(0).(*parquetschema.GroupNode).Field(0)
	require.Equal(t, labelsField.GetStableId(), labelsNode.FieldID())
	require.Equal(t, labelsField.GetType().GetList().GetElement().GetStableId(), labelsElement.FieldID())

	countersField := datasetField(t, dataset, "counters")
	countersNode := mapped.Root().Field(mapped.Root().FieldIndexByName("counters")).(*parquetschema.GroupNode)
	keyValue := countersNode.Field(0).(*parquetschema.GroupNode)
	require.Equal(t, countersField.GetStableId(), countersNode.FieldID())
	require.Equal(t, countersField.GetType().GetMap().GetKey().GetStableId(), keyValue.Field(0).FieldID())
	require.Equal(t, countersField.GetType().GetMap().GetValue().GetStableId(), keyValue.Field(1).FieldID())

	createdNode := mapped.Root().Field(mapped.Root().FieldIndexByName("created_at")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.Int64, createdNode.PhysicalType())
	require.Contains(t, createdNode.LogicalType().String(), "nanoseconds")
	require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED, diagnostic(t, diagnostics, "created_at").GetCompatibility())

	elapsedNode := mapped.Root().Field(mapped.Root().FieldIndexByName("elapsed")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.Int64, elapsedNode.PhysicalType())
	require.Equal(t, "Int(bitWidth=64, isSigned=true)", elapsedNode.LogicalType().String())
	require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED, diagnostic(t, diagnostics, "elapsed").GetCompatibility())

	attributesNode := mapped.Root().Field(mapped.Root().FieldIndexByName("attributes")).(*parquetschema.PrimitiveNode)
	require.Equal(t, "JSON", attributesNode.LogicalType().String())
	for _, test := range []struct {
		name       string
		limitation string
	}{
		{name: "attributes", limitation: "numbers to be finite"},
		{name: "opaque", limitation: "type URL to resolve"},
	} {
		jsonDiagnostic := diagnostic(t, diagnostics, test.name)
		require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED, jsonDiagnostic.GetCompatibility())
		require.Contains(t, jsonDiagnostic.GetMessage(), test.limitation)
	}

	arrowSchema, _, err := invariantarrow.Schema(dataset)
	require.NoError(t, err)
	bridge, err := compatibleArrowSchema(arrowSchema, dataset)
	require.NoError(t, err)
	properties := parquetlib.NewWriterProperties(
		parquetlib.WithRootName(dataset.GetName()),
		parquetlib.WithVersion(parquetlib.V2_LATEST),
	)
	var encoded bytes.Buffer
	writer, err := pqarrow.NewFileWriter(bridge, &encoded, properties, pqarrow.NewArrowWriterProperties())
	require.NoError(t, err)
	require.NoError(t, writer.Close())
	reader, err := file.NewParquetReader(bytes.NewReader(encoded.Bytes()))
	require.NoError(t, err)
	require.True(t, reader.MetaData().Schema.Equals(mapped))

	datasetField(t, dataset, "state").GetType().GetEnum().Closed = true
	_, closedDiagnostics, err := Schema(dataset)
	require.NoError(t, err)
	require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED, diagnostic(t, closedDiagnostics, "state").GetCompatibility())
	require.Contains(t, diagnostic(t, closedDiagnostics, "state").GetMessage(), "admits undeclared values")
}

func TestSemanticRefinementSchema(t *testing.T) {
	dataset := semanticDataset()
	mapped, diagnostics, err := Schema(dataset)
	require.NoError(t, err)

	decimalNode := mapped.Root().Field(mapped.Root().FieldIndexByName("amount")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.FixedLenByteArray, decimalNode.PhysicalType())
	decimal, ok := decimalNode.LogicalType().(parquetschema.DecimalLogicalType)
	require.True(t, ok)
	require.EqualValues(t, 18, decimal.Precision())
	require.EqualValues(t, 4, decimal.Scale())

	uuidNode := mapped.Root().Field(mapped.Root().FieldIndexByName("record_id")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.FixedLenByteArray, uuidNode.PhysicalType())
	require.Equal(t, 16, uuidNode.TypeLength())
	_, ok = uuidNode.LogicalType().(parquetschema.UUIDLogicalType)
	require.True(t, ok)

	fixedNode := mapped.Root().Field(mapped.Root().FieldIndexByName("digest")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.FixedLenByteArray, fixedNode.PhysicalType())
	require.Equal(t, 24, fixedNode.TypeLength())
	require.True(t, fixedNode.LogicalType().IsNone())

	dateNode := mapped.Root().Field(mapped.Root().FieldIndexByName("effective_date")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.Int32, dateNode.PhysicalType())
	_, ok = dateNode.LogicalType().(parquetschema.DateLogicalType)
	require.True(t, ok)

	googleDateNode := mapped.Root().Field(mapped.Root().FieldIndexByName("google_date")).(*parquetschema.PrimitiveNode)
	require.Equal(t, parquetlib.Types.Int32, googleDateNode.PhysicalType())
	_, ok = googleDateNode.LogicalType().(parquetschema.DateLogicalType)
	require.True(t, ok)

	for _, path := range []string{"amount", "record_id", "effective_date"} {
		require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_REPRESENTATION_CHANGED, diagnostic(t, diagnostics, path).GetCompatibility())
	}
	require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED, diagnostic(t, diagnostics, "google_date").GetCompatibility())
	require.Equal(t, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS, diagnostic(t, diagnostics, "digest").GetCompatibility())
}

func semanticDataset() *datav1.DatasetSchema {
	return &datav1.DatasetSchema{
		Name:          "semantic_record",
		SourceMessage: "example.SemanticRecord",
		Fields: []*datav1.Field{
			{
				Name:     "amount",
				StableId: 1,
				Presence: datav1.Presence_PRESENCE_EXPLICIT,
				Nullable: true,
				Type: &datav1.DataType{Kind: &datav1.DataType_Decimal{Decimal: &datav1.DecimalType{
					Precision: 18,
					Scale:     4,
				}}},
			},
			{
				Name:     "record_id",
				StableId: 2,
				Presence: datav1.Presence_PRESENCE_EXPLICIT,
				Nullable: true,
				Type:     &datav1.DataType{Kind: &datav1.DataType_Uuid{Uuid: &datav1.UuidType{}}},
			},
			{
				Name:     "digest",
				StableId: 3,
				Presence: datav1.Presence_PRESENCE_EXPLICIT,
				Nullable: true,
				Type: &datav1.DataType{Kind: &datav1.DataType_FixedBytes{FixedBytes: &datav1.FixedBytesType{
					ByteLength: 24,
				}}},
			},
			{
				Name:     "effective_date",
				StableId: 4,
				Presence: datav1.Presence_PRESENCE_EXPLICIT,
				Nullable: true,
				Type:     &datav1.DataType{Kind: &datav1.DataType_Date{Date: &datav1.DateType{}}},
			},
			{
				Name:     "google_date",
				StableId: 5,
				Presence: datav1.Presence_PRESENCE_EXPLICIT,
				Nullable: true,
				Type: &datav1.DataType{
					ProtobufType: "google.type.Date",
					Kind:         &datav1.DataType_Date{Date: &datav1.DateType{}},
				},
			},
		},
	}
}

func datasetField(t *testing.T, dataset *datav1.DatasetSchema, name string) *datav1.Field {
	t.Helper()
	for _, field := range dataset.GetFields() {
		if field.GetName() == name {
			return field
		}
	}
	require.FailNow(t, "missing dataset field", "name %q", name)
	return nil
}

func diagnostic(t *testing.T, diagnostics []*datav1.MappingDiagnostic, path string) *datav1.MappingDiagnostic {
	t.Helper()
	for _, item := range diagnostics {
		if item.GetFieldPath() == path {
			return item
		}
	}
	require.FailNow(t, "missing diagnostic", "path %q", path)
	return nil
}
